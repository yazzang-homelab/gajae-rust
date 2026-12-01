//! find 도구: glob/경로로 파일을 찾아 수정 시각 내림차순으로 나열한다(원본 `tools/find.ts`).

use std::collections::HashSet;
use std::path::PathBuf;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use crate::meta::{Direction, ResultBuilder, TruncationOptions};
use crate::path::{clean_pattern, display_path, format_path_relative_to_cwd, has_top_level_comma, parse_find_pattern, resolve_path, scope_display};
use crate::trunc::{DEFAULT_MAX_BYTES, truncate_head};
use crate::walk::{WalkOpts, clamp_timeout, collect_files, compile_glob};
use crate::{join_err, seconds_text};

const DESCRIPTION: &str = include_str!("../prompts/find.md");
const DEFAULT_LIMIT: usize = 1000;
const DEFAULT_TIMEOUT_SECS: f64 = 5.0;

/// `find` 도구.
#[derive(Debug, Default, Clone, Copy)]
pub struct FindTool;

struct Params {
    paths: Vec<String>,
    hidden: bool,
    gitignore: bool,
    limit: usize,
    timeout: f64,
}

fn parse_params(args: &Value) -> Result<Params, ToolError> {
    let arr = args.get("paths").and_then(Value::as_array).filter(|a| !a.is_empty()).ok_or_else(|| ToolError::new("`paths` must be a non-empty array of globs or paths"))?;
    let mut paths = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v.as_str().ok_or_else(|| ToolError::new("`paths` must contain only strings"))?;
        if has_top_level_comma(s) {
            return Err(ToolError::new("paths is an array — pass [\"a\", \"b\"] not [\"a,b\"]"));
        }
        let cleaned = clean_pattern(s);
        if cleaned.is_empty() {
            return Err(ToolError::new("`paths` must contain non-empty globs or paths"));
        }
        paths.push(cleaned);
    }
    let limit = match args.get("limit").and_then(Value::as_f64) {
        None => DEFAULT_LIMIT,
        Some(l) if l.is_finite() && l >= 1.0 => l.floor() as usize,
        Some(_) => return Err(ToolError::new("Limit must be a positive number")),
    };
    Ok(Params {
        paths,
        hidden: args.get("hidden").and_then(Value::as_bool).unwrap_or(true),
        gitignore: args.get("gitignore").and_then(Value::as_bool).unwrap_or(true),
        limit,
        timeout: args.get("timeout").and_then(Value::as_f64).filter(|t| t.is_finite()).unwrap_or(DEFAULT_TIMEOUT_SECS),
    })
}

struct Found {
    /// (표시 경로, mtime) — 아직 정렬 전.
    files: Vec<(String, Option<std::time::SystemTime>)>,
    missing: Vec<String>,
    timed_out: bool,
    /// 원본 `scopePath`: 찾은 범위의 표시 경로.
    scope_path: String,
}

/// 원본 `scopePath`(`tools/find.ts:220`). 남은 패턴이 하나면 그 밑 경로를, 여럿이면 패턴들을 `, `로 이어 보여 준다.
/// 없는 경로를 건너뛰는 것은 패턴이 둘 이상일 때뿐이다(원본 `partitionExistingPaths`).
fn scope_path(paths: &[String], missing: &[String], cwd: &std::path::Path) -> String {
    let mut effective: Vec<String> = Vec::new();
    for p in paths {
        if (paths.len() > 1 && missing.contains(p)) || effective.contains(p) {
            continue;
        }
        effective.push(p.clone());
    }
    match effective.as_slice() {
        [] => ".".to_string(),
        [only] => format_path_relative_to_cwd(cwd, &parse_find_pattern(only).0, false),
        many => scope_display(cwd, many),
    }
}

fn run_find(p: &Params, ctx: &ToolContext, deadline: std::time::Instant) -> Result<Found, ToolError> {
    let mut found = Found { files: Vec::new(), missing: Vec::new(), timed_out: false, scope_path: String::new() };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    // 진행 갱신(원본 `emitUpdate`, `tools/find.ts:354`): 처음 찾은 때 바로, 그 뒤로는 200ms 이상 지났을 때만 낸다.
    // 원본은 검색 전에 없는 경로를 가려내므로 갱신의 `scopePath`도 그 기준이다.
    let update_scope = ctx.on_update.as_ref().map(|_| {
        let missing: Vec<String> = p.paths.iter().filter(|raw| std::fs::metadata(resolve_path(&ctx.cwd, &parse_find_pattern(raw).0)).is_err()).cloned().collect();
        scope_path(&p.paths, &missing, &ctx.cwd)
    });
    let mut retained: Vec<(String, Option<std::time::SystemTime>)> = Vec::new();
    let mut last_update: Option<std::time::Instant> = None;
    for raw in &p.paths {
        let (base, glob) = parse_find_pattern(raw);
        let base_abs = resolve_path(&ctx.cwd, &base);
        if base_abs.parent().is_none() {
            return Err(ToolError::new("Searching from root directory '/' is not allowed"));
        }
        let Ok(meta) = std::fs::metadata(&base_abs) else {
            found.missing.push(raw.clone());
            continue;
        };
        let matcher = match glob.as_deref() {
            Some(g) => Some(compile_glob(g).map_err(ToolError::new)?),
            None => None,
        };
        if !meta.is_dir() && matcher.is_some() {
            return Err(ToolError::new(format!("Path is not a directory: {}", base_abs.display())));
        }
        let mut hook = |path: &std::path::Path, mtime: Option<std::time::SystemTime>| {
            let (Some(update), Some(scope)) = (ctx.on_update.as_ref(), update_scope.as_ref()) else { return };
            let shown = display_path(&ctx.cwd, path);
            retained.retain(|(n, _)| *n != shown);
            retained.push((shown, mtime));
            retained.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            retained.truncate(p.limit);
            let now = std::time::Instant::now();
            if last_update.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(200)) {
                return;
            }
            last_update = Some(now);
            let names: Vec<&str> = retained.iter().map(|(n, _)| n.as_str()).collect();
            update(ToolResult::text(names.join("\n")).with_details(json!({"scopePath": scope, "fileCount": names.len(), "files": names, "truncated": false})));
        };
        let walked = collect_files(&base_abs, matcher.as_ref(), WalkOpts { hidden: p.hidden, gitignore: p.gitignore, node_modules: false, want_mtime: true }, deadline, &ctx.cancel, Some(&mut hook));
        if walked.cancelled {
            return Err(ToolError::new("Operation aborted"));
        }
        for (path, mtime) in walked.files {
            if seen.insert(path.clone()) {
                found.files.push((display_path(&ctx.cwd, &path), mtime));
            }
        }
        if walked.timed_out {
            found.timed_out = true;
            break;
        }
    }
    if found.files.is_empty() && !found.missing.is_empty() && found.missing.len() == p.paths.len() {
        return Err(ToolError::new(format!("Path not found: {}", found.missing.join(", "))));
    }
    // 수정 시각 내림차순, 같으면 경로 오름차순(결정적 순서).
    found.files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    found.scope_path = scope_path(&p.paths, &found.missing, &ctx.cwd);
    Ok(found)
}

async fn execute_find(args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    let params = parse_params(&args)?;
    let (timeout, deadline) = clamp_timeout(params.timeout);
    let cwd_for_details = ctx.cwd.display().to_string();
    let found = {
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || run_find(&params, &ctx, deadline).map(|f| (f, params.limit)))
    }
    .await
    .map_err(join_err)??;
    let (found, limit) = found;

    let mut notice: Option<String> = None;
    let mut files = found.files;
    let limit_reached = files.len() > limit;
    files.truncate(limit);
    if found.timed_out {
        notice = Some(format!("find timed out after {}s; returning {} partial matches — increase timeout or narrow pattern", seconds_text(timeout), files.len()));
    }
    let missing_note = (!found.missing.is_empty()).then(|| format!("Skipped missing paths: {}", found.missing.join(", ")));
    let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();

    // 원본 `buildResult`(`tools/find.ts:244`). `details`의 키 순서도 원본을 따른다.
    let force_truncated = found.timed_out;
    let mut details = Map::new();
    details.insert("scopePath".into(), json!(found.scope_path));
    details.insert("fileCount".into(), json!(names.len()));
    details.insert("files".into(), json!(names));
    let tail = |details: &mut Map<String, Value>| {
        details.insert("cwd".into(), json!(cwd_for_details));
        if !found.missing.is_empty() {
            details.insert("missingPaths".into(), json!(found.missing));
        }
    };

    if names.is_empty() {
        details.insert("truncated".into(), json!(force_truncated));
        tail(&mut details);
        let mut parts = vec!["No files found matching pattern".to_string()];
        parts.extend(notice);
        parts.extend(missing_note);
        return Ok(ResultBuilder::new(details).text(parts.join("\n")).done());
    }

    let mut out = names.join("\n");
    let mut trailing: Vec<String> = Vec::new();
    trailing.extend(notice);
    trailing.extend(missing_note);
    if !trailing.is_empty() {
        out.push_str("\n\n");
        out.push_str(&trailing.join("\n"));
    }
    let truncation = truncate_head(&out, usize::MAX, DEFAULT_MAX_BYTES);
    details.insert("truncated".into(), json!(force_truncated || limit_reached || truncation.is_truncated()));
    if limit_reached {
        details.insert("resultLimitReached".into(), json!(limit));
    }
    if truncation.is_truncated() {
        details.insert("truncation".into(), truncation.to_json());
    }
    tail(&mut details);
    // 결과 수 한도와 절단 안내는 마무리 단계가 메타에서 만들어 붙인다(원본 `.limits({ resultLimit })`·`.truncation(…)`).
    let mut builder = ResultBuilder::new(details).text(truncation.content.clone());
    if limit_reached {
        builder = builder.result_limit(limit);
    }
    Ok(builder.truncation(&truncation, Direction::Head, &TruncationOptions::default()).done())
}

impl AgentTool for FindTool {
    fn name(&self) -> &str {
        "find"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"_i": {"type": "string"}, "paths": {"minItems": 1, "type": "array", "items": {"type": "string", "description": "glob including search path"}, "description": "globs including search paths"}, "hidden": {"default": true, "description": "include hidden files", "type": "boolean"}, "gitignore": {"default": true, "description": "respect gitignore", "type": "boolean"}, "limit": {"default": 1000, "description": "max results", "type": "number"}, "timeout": {"default": 5, "description": "timeout in seconds (0.5–60)", "type": "number", "minimum": 0.5, "maximum": 60}}, "required": ["paths"], "additionalProperties": false})
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(execute_find(args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn touch(p: &std::path::Path, secs_ago: u64) {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, "x").unwrap();
        let t = SystemTime::now() - Duration::from_secs(secs_ago);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    /// 도구를 돌리고 결과 마무리(한도·절단 안내 붙이기)까지 건다. 모델이 받는 결과가 이것이다.
    async fn find(d: &std::path::Path, args: Value) -> Result<ToolResult, ToolError> {
        let result = FindTool.execute("t", args, ToolContext::new(d)).await?;
        Ok(crate::meta::finish_result(result, "find", None, &crate::meta::SpillConfig::default()))
    }

    #[tokio::test]
    async fn glob_matches_sorted_by_mtime_desc() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("src/old.rs"), 300);
        touch(&d.path().join("src/new.rs"), 10);
        touch(&d.path().join("src/deep/mid.rs"), 100);
        touch(&d.path().join("src/readme.md"), 1);
        let r = find(d.path(), json!({"paths": ["src/**/*.rs"]})).await.unwrap();
        assert_eq!(r.joined_text(), "src/new.rs\nsrc/deep/mid.rs\nsrc/old.rs");
        assert_eq!(r.details.as_ref().unwrap()["fileCount"], 3);
        assert_eq!(r.details.as_ref().unwrap()["scopePath"], "src");
    }

    #[tokio::test]
    async fn gitignore_is_respected_unless_disabled() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".gitignore"), "*.log\n").unwrap();
        touch(&d.path().join("a.log"), 5);
        touch(&d.path().join("b.txt"), 5);
        let r = find(d.path(), json!({"paths": ["*.log"]})).await.unwrap();
        assert_eq!(r.joined_text(), "No files found matching pattern");
        let r = find(d.path(), json!({"paths": ["*.log"], "gitignore": false})).await.unwrap();
        assert_eq!(r.joined_text(), "a.log");
    }

    #[tokio::test]
    async fn hidden_flag_and_git_dir_skipped() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join(".env"), 5);
        touch(&d.path().join(".git/config"), 5);
        let r = find(d.path(), json!({"paths": ["."]})).await.unwrap();
        assert_eq!(r.joined_text(), ".env");
        let r = find(d.path(), json!({"paths": ["."], "hidden": false})).await.unwrap();
        assert_eq!(r.joined_text(), "No files found matching pattern");
    }

    #[tokio::test]
    async fn limit_keeps_newest_and_reports() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..5u64 {
            touch(&d.path().join(format!("f{i}.txt")), 100 + i * 10);
        }
        let r = find(d.path(), json!({"paths": ["*.txt"], "limit": 2})).await.unwrap();
        assert_eq!(r.joined_text(), "f0.txt\nf1.txt\n\n[2 results limit reached. Use limit=4 for more]");
        let details = r.details.unwrap();
        assert_eq!(details["resultLimitReached"], 2);
        assert_eq!(details["scopePath"], ".");
        assert_eq!(details["truncated"], true);
        assert_eq!(details["meta"], json!({"limits": {"resultLimit": {"reached": 2, "suggestion": 4}}}));
    }

    #[tokio::test]
    async fn errors_and_missing_notes() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("a.txt"), 5);
        assert_eq!(find(d.path(), json!({"paths": ["nope"]})).await.unwrap_err().0, "Path not found: nope");
        assert_eq!(find(d.path(), json!({"paths": ["a.txt"], "limit": 0})).await.unwrap_err().0, "Limit must be a positive number");
        assert!(find(d.path(), json!({"paths": ["a,b"]})).await.unwrap_err().0.starts_with("paths is an array"));
        assert_eq!(find(d.path(), json!({"paths": ["/"]})).await.unwrap_err().0, "Searching from root directory '/' is not allowed");
        let r = find(d.path(), json!({"paths": ["a.txt", "gone"]})).await.unwrap();
        assert_eq!(r.joined_text(), "a.txt\n\nSkipped missing paths: gone");
        let details = r.details.unwrap();
        assert_eq!(details["scopePath"], "a.txt", "없는 경로를 뺀 범위만 적는다");
        assert_eq!(details["missingPaths"], json!(["gone"]));
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let r = find(d.path(), json!({"paths": ["a.txt", "sub/"]})).await.unwrap();
        assert_eq!(r.details.unwrap()["scopePath"], "a.txt, sub/");
    }
}

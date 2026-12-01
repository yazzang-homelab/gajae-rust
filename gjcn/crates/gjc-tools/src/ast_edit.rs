//! `ast_edit` 도구: AST 패턴 재작성 미리보기를 내고, `resolve`로 적용·버린다(원본 `tools/ast-edit.ts`·`ast-edit-write-path.ts`, 실행은 `crates/pi-natives/src/ast.rs`를 옮긴 `gjc_ast::native`).
//!
//! 미리보기는 파일을 쓰지 않고, 같은 재작성을 다시 돌리는 동작을 세션의 대기 동작([`gjc_core::PendingAction`])에 건다.
//! 다음 모델 호출은 `resolve`로 강제되고(원본 도구 선택 큐), 사용자 메시지 `resolve-reminder`가 끼워진다.
//!
//! # 미구현
//! - 적용 직전의 자동 생성 파일 검사(`assertEditableFile`): 이 재구현의 `edit`·`write`에도 없다.
//! - 내부 주소는 `local://`만 푼다. TUI 렌더러는 옮기지 않았다.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_ast::native::{self, ReplaceChange, ReplaceFileChange, ReplaceOptions, ReplaceResult};
use gjc_core::{AgentTool, PendingAction, Reminder, SessionScope, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use crate::ast_scope::{FileRecorder, Section, Target, cap_parse_errors, code_frame_line, format_grouped_files, format_parse_errors, format_result_path, rebase_path, resolve_scope};
use crate::edit_mode::{DisplayOptions, EditModeContext};
use crate::hashline::{HL_BODY_SEP, compute_line_hash};
use crate::join_err;
use crate::local::{enforce_plan_write, resolve_plan_path};
use crate::meta::ResultBuilder;
use crate::prompt_text::wrap_untrusted_content;

const DESCRIPTION: &str = include_str!("../prompts/ast_edit.md");
const OUTSIDE_ROOT_MESSAGE: &str = "AST edit target resolves outside its root";

/// `ast_edit` 도구.
#[derive(Default)]
pub struct AstEditTool {
    enabled: bool,
    ctx: Option<Arc<EditModeContext>>,
}

impl AstEditTool {
    /// `enabled`는 `astEdit.enabled` 설정.
    pub fn new(enabled: bool, ctx: Option<Arc<EditModeContext>>) -> Self {
        Self { enabled, ctx }
    }
}

#[derive(Clone)]
struct EditCall {
    rewrites: Vec<(String, String)>,
    dry_run: bool,
    max_files: u32,
}

/// 원본 `$pickenvpos(["GJC_MAX_AST_FILES","PI_MAX_AST_FILES"], 1000)`: 양수인 첫 환경 변수.
fn max_files() -> u32 {
    for name in ["GJC_MAX_AST_FILES", "PI_MAX_AST_FILES"] {
        if let Some(n) = std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|n| *n > 0.0 && n.is_finite()) {
            return n.floor() as u32;
        }
    }
    1000
}

/// 원본 `runAstEditTargets`/`runAstEditOnce`.
fn run_once(targets: Option<&[Target]>, search_path: &str, glob: Option<&str>, call: &EditCall, cancelled: &dyn Fn() -> bool) -> Result<ReplaceResult, ToolError> {
    let opts = |path: &str, glob: Option<String>| ReplaceOptions { rewrites: call.rewrites.clone(), path: path.to_string(), glob, dry_run: call.dry_run, max_files: Some(call.max_files), fail_on_parse_error: false };
    let Some(targets) = targets else {
        return native::ast_edit(opts(search_path, glob.map(str::to_string)), cancelled).map_err(ToolError::new);
    };
    let mut agg = ReplaceResult { changes: Vec::new(), file_changes: Vec::new(), total_replacements: 0, files_touched: 0, files_searched: 0, applied: !call.dry_run, limit_reached: false, parse_errors: None };
    let mut counts: Vec<(String, u32)> = Vec::new();
    let mut parse_errors = Vec::new();
    for target in targets {
        let r = native::ast_edit(opts(&target.base_path, target.glob.clone()), cancelled).map_err(ToolError::new)?;
        agg.total_replacements += r.total_replacements;
        agg.files_searched += r.files_searched;
        agg.limit_reached |= r.limit_reached;
        agg.applied = agg.applied && r.applied;
        parse_errors.extend(r.parse_errors.unwrap_or_default());
        for change in r.changes {
            let path = rebase_path(&target.base_path, &change.path, search_path);
            agg.changes.push(ReplaceChange { path, ..change });
        }
        for fc in r.file_changes {
            let path = rebase_path(&target.base_path, &fc.path, search_path);
            match counts.iter_mut().find(|(p, _)| *p == path) {
                Some((_, c)) => *c += fc.count,
                None => counts.push((path, fc.count)),
            }
        }
    }
    agg.files_touched = counts.len() as u32;
    agg.file_changes = counts.into_iter().map(|(path, count)| ReplaceFileChange { path, count }).collect();
    agg.parse_errors = (!parse_errors.is_empty()).then_some(parse_errors);
    Ok(agg)
}

/// 원본 `path.relative`가 `..`로 시작하지 않는지(`staysInside`).
fn stays_inside(root: &Path, target: &Path) -> bool {
    target.starts_with(root)
}

fn real_or_lexical(p: &Path) -> Result<PathBuf, ToolError> {
    match std::fs::canonicalize(p) {
        Ok(r) => Ok(r),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(crate::path::lexical_normalize(p)),
        Err(e) => Err(ToolError::new(e.to_string())),
    }
}

/// 원본 `astEditSingleFileOutsideReferenceRoot`: 네이티브 쓰기가 따라갈 실제 경로가 기준 루트를 벗어나면 그 어휘 경로를 돌려준다.
fn outside_reference_root(cwd: &Path, candidates: &[String], files: bool, directories: bool) -> Result<Option<String>, ToolError> {
    let resolved_cwd = crate::path::lexical_normalize(cwd);
    let real_cwd = real_or_lexical(&resolved_cwd)?;
    for candidate in candidates {
        let lexical = crate::path::lexical_normalize(&resolved_cwd.join(candidate));
        let lexical_str = lexical.to_string_lossy().into_owned();
        let followed = match std::fs::canonicalize(&lexical) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 이름 끝 공백이 `trim()`으로 달라지는 없는 이름은 다른 항목을 고를 수 있어 막는다.
                if directories && lexical_str != crate::hashline::js_trim(&lexical_str) {
                    return Ok(Some(lexical_str));
                }
                continue;
            }
            Err(e) => return Err(ToolError::new(e.to_string())),
        };
        let meta = match std::fs::metadata(&followed) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(ToolError::new(e.to_string())),
        };
        if meta.is_file() {
            if !files {
                continue;
            }
        } else if meta.is_dir() {
            if !directories {
                continue;
            }
        } else {
            continue;
        }
        let root = if stays_inside(&resolved_cwd, &lexical) || stays_inside(&real_cwd, &lexical) {
            real_cwd.clone()
        } else {
            real_or_lexical(lexical.parent().unwrap_or(&lexical))?
        };
        if !stays_inside(&root, &followed) {
            return Ok(Some(lexical_str));
        }
    }
    Ok(None)
}

fn plural(n: u32) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// 원본 `formatCount("replacement", n)`.
fn count_label(noun: &str, n: u32) -> String {
    format!("{n} {noun}{}", plural(n))
}

/// JS `String.prototype.slice(0, 120)`(UTF-16 단위)와 같은 길이로 자른다.
fn clip_120(s: &str) -> String {
    let (mut units, mut out) = (0usize, String::new());
    for c in s.chars() {
        units += c.len_utf16();
        if units > 120 {
            break;
        }
        out.push(c);
    }
    out
}

/// 한 파일의 변경 요약(`path`는 미리보기 파일 이름, 개수는 파일별 대체 수).
#[derive(Clone, Default)]
struct FileCounts(Vec<(String, u32)>);

impl FileCounts {
    fn add(&mut self, path: &str, n: u32) {
        match self.0.iter_mut().find(|(p, _)| p == path) {
            Some((_, c)) => *c += n,
            None => self.0.push((path.to_string(), n)),
        }
    }
    fn get(&self, path: &str) -> Option<u32> {
        self.0.iter().find(|(p, _)| p == path).map(|(_, c)| *c)
    }
}

struct Shared {
    call: EditCall,
    cwd: PathBuf,
    scope: Option<Arc<SessionScope>>,
    targets: Option<Vec<Target>>,
    search_path: String,
    glob: Option<String>,
    is_directory: bool,
    scope_path: String,
    preview_files: Vec<String>,
    preview_counts: FileCounts,
    preview_total: u32,
    preview_touched: u32,
}

fn build_details(r: &ReplaceResult, parse: &(Vec<String>, usize), scope_path: &str, files: &[String], counts: &FileCounts) -> Map<String, Value> {
    let mut d = Map::new();
    d.insert("totalReplacements".into(), json!(r.total_replacements));
    d.insert("filesTouched".into(), json!(r.files_touched));
    d.insert("filesSearched".into(), json!(r.files_searched));
    d.insert("applied".into(), json!(r.applied));
    d.insert("limitReached".into(), json!(r.limit_reached));
    if !parse.0.is_empty() {
        d.insert("parseErrors".into(), json!(parse.0));
        d.insert("parseErrorsTotal".into(), json!(parse.1));
    }
    d.insert("scopePath".into(), json!(scope_path));
    d.insert("files".into(), json!(files));
    d.insert("fileReplacements".into(), json!(files.iter().map(|p| json!({"path": p, "count": counts.get(p).unwrap_or(0)})).collect::<Vec<_>>()));
    d
}

/// 적용: 원본 `apply` 콜백.
fn apply_preview(sh: &Shared) -> Result<ToolResult, ToolError> {
    for f in &sh.preview_files {
        enforce_plan_write(&sh.cwd, sh.scope.as_deref(), f)?;
    }
    // 원본 `assertWorkflowMutationRawPathsAllowed`(ast-edit.ts:379): 지연 적용도 `.gjc`와 계획 단계 경계를 지킨다.
    let session_id = sh.scope.as_deref().map(gjc_core::SessionScope::session_id);
    let raw_paths = crate::workflow_guard::ast_edit_preview_write_paths(&sh.cwd, &sh.preview_files);
    crate::workflow_guard::assert_raw_paths_allowed(&sh.cwd, sh.scope.as_deref(), session_id.as_deref(), None, &raw_paths, false).map_err(ToolError::new)?;
    for f in &sh.preview_files {
        // 계획 파일 돌리기만 확인한다(`assertEditableFile` 대응 가드는 없다).
        resolve_plan_path(&sh.cwd, sh.scope.as_deref(), f)?;
    }
    let roots: Vec<String> = match &sh.targets {
        Some(t) => t.iter().map(|t| t.base_path.clone()).collect(),
        None => vec![sh.search_path.clone()],
    };
    if let Some(outside) = outside_reference_root(&sh.cwd, &roots, true, true)? {
        return Err(ToolError::new(format!("{OUTSIDE_ROOT_MESSAGE}: {outside}")));
    }
    let call = EditCall { dry_run: false, ..sh.call.clone() };
    // 네이티브 실패는 napi `Error`라 ToolError가 아니어서 `Apply failed: `가 붙는다(원본 `runResolveInvocation`).
    let result = run_once(sh.targets.as_deref(), &sh.search_path, sh.glob.as_deref(), &call, &|| false).map_err(|e| ToolError::new(format!("Apply failed: {}", e.0)))?;
    let capped = cap_parse_errors(result.parse_errors.as_deref());
    let format_path = |p: &str| format_result_path(p, sh.is_directory, &sh.search_path, &sh.cwd);
    let mut recorder = FileRecorder::default();
    let mut counts = FileCounts::default();
    for fc in &result.file_changes {
        let rel = format_path(&fc.path);
        recorder.record(&rel);
        counts.add(&rel, fc.count);
    }
    for c in &result.changes {
        recorder.record(&format_path(&c.path));
    }
    let details = build_details(&result, &capped, &sh.scope_path, &recorder.list, &counts);
    let stale = result.total_replacements != sh.preview_total
        || result.files_touched != sh.preview_touched
        || sh.preview_files.iter().any(|f| counts.get(f) != sh.preview_counts.get(f))
        || recorder.list.iter().any(|f| sh.preview_counts.get(f) != counts.get(f));
    let (pr, pf) = (plural(sh.preview_total), plural(sh.preview_touched));
    if stale {
        let text = if result.total_replacements == 0 {
            format!("Preview is stale / no longer matches; no replacements were applied. Preview expected {} replacement{pr} in {} file{pf}.", sh.preview_total, sh.preview_touched)
        } else if result.total_replacements < sh.preview_total {
            format!("Preview is stale / no longer matches; only {} of {} replacements were applied in {} of {} files.", result.total_replacements, sh.preview_total, result.files_touched, sh.preview_touched)
        } else {
            format!("Preview is stale / no longer matches; applied {} replacements but preview expected {}.", result.total_replacements, sh.preview_total)
        };
        let mut r = ResultBuilder::new(details).text(text).done();
        r.is_error = true;
        return Ok(r);
    }
    let text = format!("Applied {} replacement{} in {} file{}.", result.total_replacements, plural(result.total_replacements), result.files_touched, plural(result.files_touched));
    Ok(ResultBuilder::new(details).text(text).done())
}

async fn execute_edit(args: Value, ctx: ToolContext, hash_lines: bool) -> Result<ToolResult, ToolError> {
    let ops_raw = args.get("ops").and_then(Value::as_array).ok_or_else(|| ToolError::new("Missing required parameter: ops"))?;
    let mut ops: Vec<(String, String)> = Vec::new();
    for (index, entry) in ops_raw.iter().enumerate() {
        let pat = entry.get("pat").and_then(Value::as_str).unwrap_or_default();
        if pat.is_empty() {
            return Err(ToolError::new(format!("`ops[{index}].pat` must be a non-empty pattern")));
        }
        ops.push((pat.to_string(), entry.get("out").and_then(Value::as_str).unwrap_or_default().to_string()));
    }
    if ops.is_empty() {
        return Err(ToolError::new("`ops` must include at least one op entry"));
    }
    let mut rewrites: Vec<(String, String)> = Vec::new();
    for (pat, out) in &ops {
        if rewrites.iter().any(|(p, _)| p == pat) {
            return Err(ToolError::new(format!("Duplicate rewrite pattern: {pat}")));
        }
        rewrites.push((pat.clone(), out.clone()));
    }
    let paths: Vec<String> = args
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::new("Missing required parameter: paths"))?
        .iter()
        .map(|p| p.as_str().map(str::to_string).ok_or_else(|| ToolError::new("`paths` must contain only strings")))
        .collect::<Result<_, _>>()?;
    let call = EditCall { rewrites, dry_run: true, max_files: max_files() };
    let scope = resolve_scope(&paths, &ctx, "rewrite")?;
    let cwd = ctx.cwd.clone();
    let roots: Vec<String> = match &scope.multi_targets {
        Some(t) => t.iter().map(|t| t.base_path.clone()).collect(),
        None => vec![scope.search_path.clone()],
    };
    if let Some(outside) = outside_reference_root(&cwd, &roots, false, true)? {
        return Err(ToolError::new(format!("{OUTSIDE_ROOT_MESSAGE}: {outside}")));
    }
    let result = {
        let (scope, call, ctx) = (scope.clone(), call.clone(), ctx.clone());
        tokio::task::spawn_blocking(move || run_once(scope.multi_targets.as_deref(), &scope.search_path, scope.glob_filter.as_deref(), &call, &|| ctx.cancel.is_cancelled())).await.map_err(join_err)??
    };
    let capped = cap_parse_errors(result.parse_errors.as_deref());
    let format_path = |p: &str| format_result_path(p, scope.is_directory, &scope.search_path, &cwd);

    let mut recorder = FileRecorder::default();
    let mut counts = FileCounts::default();
    let mut by_file: Vec<(String, Vec<&ReplaceChange>)> = Vec::new();
    for fc in &result.file_changes {
        let rel = format_path(&fc.path);
        recorder.record(&rel);
        counts.add(&rel, fc.count);
    }
    for c in &result.changes {
        let rel = format_path(&c.path);
        recorder.record(&rel);
        match by_file.iter_mut().find(|(p, _)| *p == rel) {
            Some((_, v)) => v.push(c),
            None => by_file.push((rel, vec![c])),
        }
    }
    let mut details = build_details(&result, &capped, &scope.scope_path, &recorder.list, &FileCounts::default());
    details.insert("searchPath".into(), json!(scope.search_path));
    details.insert("fileReplacements".into(), json!([]));

    if result.total_replacements == 0 {
        let parse_message = if capped.0.is_empty() { String::new() } else { format!("\n{}", format_parse_errors(&capped.0, capped.1).join("\n")) };
        return Ok(ResultBuilder::new(details).text(wrap_untrusted_content(&format!("No replacements made{parse_message}"))).done());
    }

    let render_file = |rel: &str| -> (Vec<String>, Vec<String>) {
        let (mut model, mut display) = (Vec::new(), Vec::new());
        let changes: &[&ReplaceChange] = by_file.iter().find(|(p, _)| p == rel).map_or(&[], |(_, v)| v.as_slice());
        let width = changes.iter().map(|c| c.start_line.to_string().len()).max().unwrap_or(0);
        for c in changes {
            let before = clip_120(c.before.split('\n').next().unwrap_or(""));
            let after = clip_120(c.after.split('\n').next().unwrap_or(""));
            let before_first = c.before.split('\n').next().unwrap_or("");
            let after_first = c.after.split('\n').next().unwrap_or("");
            let (before_ref, after_ref, sep) = if hash_lines {
                (format!("{}{}", c.start_line, compute_line_hash(before_first)), format!("{}{}", c.start_line, compute_line_hash(after_first)), HL_BODY_SEP.to_string())
            } else {
                (format!("{}:{}", c.start_line, c.start_column), format!("{}:{}", c.start_line, c.start_column), " ".to_string())
            };
            model.push(format!("-{before_ref}{sep}{before}"));
            model.push(format!("+{after_ref}{sep}{after}"));
            display.push(code_frame_line("-", c.start_line as usize, &before, width));
            display.push(code_frame_line("+", c.start_line as usize, &after, width));
        }
        (model, display)
    };
    let (mut output, display_lines) = if scope.is_directory {
        format_grouped_files(&recorder.list, |rel| {
            let (model, display) = render_file(rel);
            Section { header_suffix: format!(" ({})", count_label("replacement", counts.get(rel).unwrap_or(0))), model, display }
        })
    } else {
        let (mut model, mut display) = (Vec::new(), Vec::new());
        for rel in &recorder.list {
            let (m, d) = render_file(rel);
            model.extend(m);
            display.extend(d);
        }
        (model, display)
    };
    details.insert("fileReplacements".into(), json!(recorder.list.iter().map(|p| json!({"path": p, "count": counts.get(p).unwrap_or(0)})).collect::<Vec<_>>()));
    details.insert("displayContent".into(), json!(display_lines.join("\n")));
    if result.limit_reached {
        output.push(String::new());
        output.push("Limit reached; narrow paths.".into());
    }
    if !capped.0.is_empty() {
        output.push(String::new());
        output.extend(format_parse_errors(&capped.0, capped.1));
    }

    if !result.applied && result.total_replacements > 0
        && let Some(session) = ctx.scope.clone() {
            let label = format!("AST Edit: {} replacement{} in {} file{}", result.total_replacements, plural(result.total_replacements), result.files_touched, plural(result.files_touched));
            let shared = Arc::new(Shared {
                call: call.clone(),
                cwd: cwd.clone(),
                scope: Some(session.clone()),
                targets: scope.multi_targets.clone(),
                search_path: scope.search_path.clone(),
                glob: scope.glob_filter.clone(),
                is_directory: scope.is_directory,
                scope_path: scope.scope_path.clone(),
                preview_files: recorder.list.clone(),
                preview_counts: counts.clone(),
                preview_total: result.total_replacements,
                preview_touched: result.files_touched,
            });
            session.set_pending_action(PendingAction {
                label,
                source_tool: "ast_edit".into(),
                apply: Box::new(move || {
                    let shared = shared.clone();
                    Box::pin(async move { tokio::task::spawn_blocking(move || apply_preview(&shared)).await.map_err(join_err)? })
                }),
            });
            session.push_reminder(Reminder {
                custom_type: "resolve-reminder".into(),
                text: "<system-reminder>\nThis is a preview. Call the `resolve` tool to apply or discard these changes.\n</system-reminder>".into(),
                details: json!({"toolName": "ast_edit"}),
            });
        }
    Ok(ResultBuilder::new(details).text(wrap_untrusted_content(&output.join("\n"))).done())
}

impl AgentTool for AstEditTool {
    fn name(&self) -> &str {
        "ast_edit"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": {"type": "string"},
                "ops": {"minItems": 1, "type": "array", "items": {"type": "object", "properties": {"pat": {"type": "string", "description": "ast pattern"}, "out": {"type": "string", "description": "replacement template"}}, "required": ["pat", "out"], "additionalProperties": false}, "description": "rewrite ops"},
                "paths": {"minItems": 1, "type": "array", "items": {"type": "string", "description": "file, directory, glob, or internal URL to rewrite"}, "description": "files, directories, globs, or internal URLs to rewrite"},
            },
            "required": ["ops", "paths"],
            "additionalProperties": false,
        })
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            if !self.enabled {
                return Err(ToolError::new("Tool \"ast_edit\" failed to load"));
            }
            let hash_lines = match &self.ctx {
                Some(c) => c.display(DisplayOptions::default()).hash_lines,
                None => true,
            };
            execute_edit(args, ctx, hash_lines).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast_grep::AstGrepTool;
    use gjc_core::UserContentBlock;

    fn text_of(r: &ToolResult) -> String {
        r.content.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.clone()) } else { None }).collect::<Vec<_>>().join("\n")
    }

    fn tree() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().expect("임시 폴더");
        std::fs::write(dir.path().join("a.ts"), "const a = foo(1, 2);\nconst b = foo(3);\n").expect("파일");
        let mut ctx = ToolContext::new(dir.path());
        ctx.scope = Some(Arc::new(SessionScope::new("ast-test")));
        (dir, ctx)
    }

    #[tokio::test]
    async fn 미리보기는_파일을_쓰지_않고_대기_동작을_건다() {
        let (dir, ctx) = tree();
        let tool = AstEditTool::new(true, None);
        let r = tool.execute("c1", json!({"ops": [{"pat": "foo($A)", "out": "bar($A)"}], "paths": ["a.ts"]}), ctx.clone()).await.expect("미리보기");
        assert_eq!(text_of(&r), "<untrusted-content>\n-2rt|foo(3)\n+2yr|bar(3)\n</untrusted-content>");
        assert!(std::fs::read_to_string(dir.path().join("a.ts")).unwrap().contains("foo(3)"));
        let scope = ctx.scope.as_ref().unwrap();
        let pending = scope.pending_action().expect("대기 동작");
        assert_eq!(pending.label, "AST Edit: 1 replacement in 1 file");
        assert_eq!(scope.take_forced_tool(), Some("resolve"));
        assert_eq!(scope.take_forced_tool(), None, "강제는 한 호출에만");
        let applied = (pending.apply)().await.expect("적용");
        assert_eq!(text_of(&applied), "Applied 1 replacement in 1 file.");
        assert!(std::fs::read_to_string(dir.path().join("a.ts")).unwrap().contains("bar(3)"));
    }

    #[tokio::test]
    async fn 미리본_뒤_파일이_바뀌면_낡은_미리보기로_오류_결과를_낸다() {
        let (dir, ctx) = tree();
        let tool = AstEditTool::new(true, None);
        tool.execute("c1", json!({"ops": [{"pat": "foo($A)", "out": "bar($A)"}], "paths": ["a.ts"]}), ctx.clone()).await.expect("미리보기");
        std::fs::write(dir.path().join("a.ts"), "const a = foo(1, 2);\nconst b = foo(3);\nfoo(4);\n").expect("파일");
        let pending = ctx.scope.as_ref().unwrap().pending_action().expect("대기 동작");
        let r = (pending.apply)().await.expect("적용");
        assert!(r.is_error);
        assert_eq!(text_of(&r), "Preview is stale / no longer matches; applied 2 replacements but preview expected 1.");
    }

    #[tokio::test]
    async fn 오류_문구는_원본과_같다() {
        let (_dir, ctx) = tree();
        let tool = AstEditTool::new(true, None);
        let err = tool.execute("c", json!({"ops": [{"pat": "foo($A)", "out": "x"}, {"pat": "foo($A)", "out": "y"}], "paths": ["a.ts"]}), ctx.clone()).await.unwrap_err();
        assert_eq!(err.0, "Duplicate rewrite pattern: foo($A)");
        let err = tool.execute("c", json!({"ops": [{"pat": "", "out": "x"}], "paths": ["a.ts"]}), ctx.clone()).await.unwrap_err();
        assert_eq!(err.0, "`ops[0].pat` must be a non-empty pattern");
        let err = tool.execute("c", json!({"ops": [{"pat": "foo($A)", "out": "x"}], "paths": ["nope"]}), ctx.clone()).await.unwrap_err();
        assert_eq!(err.0, "Path not found: nope");
        let off = AstEditTool::new(false, None);
        assert_eq!(off.execute("c", json!({}), ctx).await.unwrap_err().0, "Tool \"ast_edit\" failed to load");
    }

    #[tokio::test]
    async fn ast_grep은_줄_표지와_메타_변수를_낸다() {
        let (_dir, ctx) = tree();
        let tool = AstGrepTool::new(true, None);
        let r = tool.execute("c", json!({"pat": "foo($A)", "paths": ["a.ts"]}), ctx.clone()).await.expect("검색");
        let t = text_of(&r);
        assert_eq!(t, "<untrusted-content>\n*2rt|foo(3)\n  meta: A=3\n</untrusted-content>");
        let multi = tool.execute("c", json!({"pat": "foo($$$A)", "paths": ["a.ts"]}), ctx.clone()).await.expect("검색");
        assert!(text_of(&multi).contains("*1ya|foo(1, 2)\n  meta: A=[1, ,, 2]"), "{}", text_of(&multi));
        let none = tool.execute("c", json!({"pat": "zzz($A)", "paths": ["a.ts"]}), ctx.clone()).await.expect("검색");
        assert_eq!(text_of(&none), "<untrusted-content>\nNo matches found\n</untrusted-content>");
        let err = tool.execute("c", json!({"pat": "foo($A)", "paths": ["a.ts"], "skip": -1}), ctx).await.unwrap_err();
        assert_eq!(err.0, "skip must be a non-negative number");
    }
}

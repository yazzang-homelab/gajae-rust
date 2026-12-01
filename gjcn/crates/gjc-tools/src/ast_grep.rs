//! `ast_grep` 도구: AST 패턴으로 코드를 구조 검색한다(원본 `tools/ast-grep.ts`, 실행은 `crates/pi-natives/src/ast.rs`를 옮긴 `gjc_ast::native`).
//!
//! 도구는 `astGrep.enabled`(기본 켜짐)일 때 만들어진다(원본 `createIf`). 꺼져 있으면 처음 쓸 때 `Tool "ast_grep" failed to load`로 실패한다.
//!
//! # 원본과 다른 점
//! - 내부 주소는 `local://`만 푼다(`ast_scope` 참고).
//! - TUI 렌더러(`astGrepToolRenderer`)는 옮기지 않았다. 도구 결과의 `displayContent`는 같다.

use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_ast::native::{self, FindMatch, FindOptions, FindResult};
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::ast_scope::{FileRecorder, Section, Target, cap_parse_errors, code_frame_line, format_grouped_files, format_parse_errors, format_result_path, rebase_path, resolve_scope};
use crate::edit_mode::{DisplayOptions, EditModeContext, FileDisplayMode};
use crate::hashline::{format_match_line, js_trim};
use crate::join_err;
use crate::meta::ResultBuilder;
use crate::prompt_text::wrap_untrusted_content;
use crate::recipe_runners::locale_compare;

const DESCRIPTION: &str = include_str!("../prompts/ast_grep.md");
const DEFAULT_AST_LIMIT: u32 = 50;

/// `ast_grep` 도구.
#[derive(Default)]
pub struct AstGrepTool {
    enabled: bool,
    ctx: Option<Arc<EditModeContext>>,
}

impl AstGrepTool {
    /// `enabled`는 `astGrep.enabled` 설정. `ctx`는 read·search·edit와 같이 쥐는 edit 모드 상태(표시 모드).
    pub fn new(enabled: bool, ctx: Option<Arc<EditModeContext>>) -> Self {
        Self { enabled, ctx }
    }

    fn display_mode(&self) -> FileDisplayMode {
        match &self.ctx {
            Some(ctx) => ctx.display(DisplayOptions::default()),
            None => FileDisplayMode { hash_lines: true, line_numbers: true },
        }
    }
}

struct Params {
    pat: String,
    paths: Vec<String>,
    skip: u32,
}

fn parse_params(args: &Value) -> Result<Params, ToolError> {
    let pat = args.get("pat").and_then(Value::as_str).ok_or_else(|| ToolError::new("Missing required parameter: pat"))?;
    let pat = js_trim(pat);
    if pat.is_empty() {
        return Err(ToolError::new("`pat` must be a non-empty pattern"));
    }
    let skip = match args.get("skip").and_then(Value::as_f64) {
        None => 0.0,
        Some(s) => s.floor(),
    };
    if !skip.is_finite() || skip < 0.0 {
        return Err(ToolError::new("skip must be a non-negative number"));
    }
    let paths = args
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolError::new("Missing required parameter: paths"))?
        .iter()
        .map(|p| p.as_str().map(str::to_string).ok_or_else(|| ToolError::new("`paths` must contain only strings")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Params { pat: pat.to_string(), paths, skip: skip.min(f64::from(u32::MAX)) as u32 })
}

/// 원본 `runMultiTargetAstGrep`: 대상마다 따로 찾아 공통 밑 경로 기준으로 다시 모으고 정렬·쪽 나눔한다.
fn run_multi_target(targets: &[Target], patterns: &[String], common_base: &str, skip: u32, ctx: &ToolContext) -> Result<FindResult, ToolError> {
    let limit = DEFAULT_AST_LIMIT;
    let cancelled = || ctx.cancel.is_cancelled();
    let mut aggregated: Vec<FindMatch> = Vec::new();
    let mut parse_errors: Vec<String> = Vec::new();
    let (mut total, mut searched, mut limit_reached) = (0u32, 0u32, false);
    for target in targets {
        let result = native::ast_grep(
            FindOptions { patterns: patterns.to_vec(), path: target.base_path.clone(), glob: target.glob.clone(), offset: 0, limit: Some(skip + limit + 1), include_meta: true },
            &cancelled,
        )
        .map_err(ToolError::new)?;
        total += result.total_matches;
        searched += result.files_searched;
        limit_reached |= result.limit_reached;
        parse_errors.extend(result.parse_errors.unwrap_or_default());
        for m in result.matches {
            let rebased = rebase_path(&target.base_path, &m.path, common_base);
            aggregated.push(FindMatch { path: rebased, ..m });
        }
    }
    aggregated.sort_by(|l, r| {
        locale_compare(&l.path, &r.path)
            .then(l.start_line.cmp(&r.start_line))
            .then(l.start_column.cmp(&r.start_column))
            .then(l.byte_start.cmp(&r.byte_start))
            .then(l.byte_end.cmp(&r.byte_end))
    });
    let files_with_matches = aggregated.iter().map(|m| m.path.as_str()).collect::<std::collections::HashSet<_>>().len() as u32;
    let visible: Vec<FindMatch> = aggregated.into_iter().skip(skip as usize).collect();
    let more = visible.len() > limit as usize;
    Ok(FindResult {
        matches: visible.into_iter().take(limit as usize).collect(),
        total_matches: total,
        files_with_matches,
        files_searched: searched,
        limit_reached: limit_reached || more,
        parse_errors: (!parse_errors.is_empty()).then_some(parse_errors),
    })
}

/// `m.metaVariables`를 `KEY=value, …`로(키는 `localeCompare` 차례).
fn serialize_meta(meta: &std::collections::HashMap<String, String>) -> String {
    let mut entries: Vec<(&String, &String)> = meta.iter().collect();
    entries.sort_by(|a, b| locale_compare(a.0, b.0));
    entries.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
}

async fn execute_grep(args: Value, ctx: ToolContext, hash_lines: bool) -> Result<ToolResult, ToolError> {
    let params = parse_params(&args)?;
    let patterns = vec![params.pat.clone()];
    let skip = params.skip;
    let scope = resolve_scope(&params.paths, &ctx, "search")?;
    let cwd = ctx.cwd.clone();
    let result = {
        let (scope, ctx) = (scope.clone(), ctx.clone());
        tokio::task::spawn_blocking(move || -> Result<FindResult, ToolError> {
            if let Some(targets) = &scope.multi_targets {
                return run_multi_target(targets, &patterns, &scope.search_path, skip, &ctx);
            }
            let cancelled = || ctx.cancel.is_cancelled();
            native::ast_grep(FindOptions { patterns, path: scope.search_path.clone(), glob: scope.glob_filter.clone(), offset: skip, limit: None, include_meta: true }, &cancelled).map_err(ToolError::new)
        })
        .await
        .map_err(join_err)??
    };

    // 파일 경로 앞의 `경로: ` 머리를 떼어 `<파일>: parse error …` 가운데만 남긴다.
    let parse_error_re = Regex::new(r"^.+: (.+: parse error \(syntax tree contains error nodes\))$").map_err(|e| ToolError::new(e.to_string()))?;
    let normalized: Vec<String> = result.parse_errors.iter().flatten().map(|e| parse_error_re.captures(e).map_or_else(|| e.clone(), |c| c[1].to_string())).collect();
    let (capped_errors, errors_total) = cap_parse_errors(Some(&normalized));
    let format_path = |file: &str| format_result_path(file, scope.is_directory, &scope.search_path, &cwd);

    let mut recorder = FileRecorder::default();
    let mut matches_by_file: Vec<(String, Vec<&FindMatch>)> = Vec::new();
    for m in &result.matches {
        let rel = format_path(&m.path);
        recorder.record(&rel);
        match matches_by_file.iter_mut().find(|(p, _)| *p == rel) {
            Some((_, v)) => v.push(m),
            None => matches_by_file.push((rel, vec![m])),
        }
    }

    let mut details = Map::new();
    details.insert("matchCount".into(), json!(result.total_matches));
    details.insert("fileCount".into(), json!(result.files_with_matches));
    details.insert("filesSearched".into(), json!(result.files_searched));
    details.insert("limitReached".into(), json!(result.limit_reached));
    if !capped_errors.is_empty() {
        details.insert("parseErrors".into(), json!(capped_errors));
        details.insert("parseErrorsTotal".into(), json!(errors_total));
    }
    details.insert("scopePath".into(), json!(scope.scope_path));
    details.insert("searchPath".into(), json!(scope.search_path));
    details.insert("files".into(), json!(recorder.list));
    details.insert("fileMatches".into(), json!([]));

    if result.matches.is_empty() {
        let note = if capped_errors.is_empty() {
            "No matches found".to_string()
        } else {
            "No matches found. Parse issues mean the query may be mis-scoped; narrow `paths` before concluding absence.".to_string()
        };
        let parse_message = if capped_errors.is_empty() { String::new() } else { format!("\n{}", format_parse_errors(&capped_errors, errors_total).join("\n")) };
        return Ok(ResultBuilder::new(details).text(wrap_untrusted_content(&format!("{note}{parse_message}"))).done());
    }

    let mut file_match_counts: Vec<(String, usize)> = Vec::new();
    let mut render_file = |rel: &str| -> Section {
        let (mut model, mut display) = (Vec::new(), Vec::new());
        let file_matches: &[&FindMatch] = matches_by_file.iter().find(|(p, _)| p == rel).map_or(&[], |(_, v)| v.as_slice());
        let prepared: Vec<(&FindMatch, Vec<&str>)> = file_matches.iter().map(|m| (*m, m.text.split('\n').collect())).collect();
        let width = prepared.iter().map(|(m, lines)| m.start_line.to_string().len().max((m.start_line as usize + lines.len() - 1).to_string().len())).max().unwrap_or(0);
        for (m, lines) in &prepared {
            for (index, line) in lines.iter().enumerate() {
                let line_number = m.start_line as usize + index;
                let is_match = index == 0;
                model.push(format_match_line(line_number, line, is_match, hash_lines));
                display.push(code_frame_line(if is_match { "*" } else { "" }, line_number, line, width));
            }
            if let Some(meta) = m.meta_variables.as_ref().filter(|meta| !meta.is_empty()) {
                let serialized = serialize_meta(meta);
                model.push(format!("  meta: {serialized}"));
                display.push(format!("  meta: {serialized}"));
            }
            match file_match_counts.iter_mut().find(|(p, _)| p == rel) {
                Some((_, c)) => *c += 1,
                None => file_match_counts.push((rel.to_string(), 1)),
            }
        }
        Section { header_suffix: String::new(), model, display }
    };
    let (mut output, display_lines) = if scope.is_directory {
        format_grouped_files(&recorder.list, &mut render_file)
    } else {
        let (mut model, mut display) = (Vec::new(), Vec::new());
        for rel in &recorder.list {
            let section = render_file(rel);
            model.extend(section.model);
            display.extend(section.display);
        }
        (model, display)
    };
    let count_of = |p: &str| file_match_counts.iter().find(|(q, _)| q == p).map_or(0, |(_, c)| *c);
    details.insert("fileMatches".into(), json!(recorder.list.iter().map(|p| json!({"path": p, "count": count_of(p)})).collect::<Vec<_>>()));
    details.insert("displayContent".into(), json!(display_lines.join("\n")));
    if result.limit_reached {
        output.push(String::new());
        output.push("Result limit reached; narrow paths or increase limit.".into());
    }
    if !capped_errors.is_empty() {
        output.push(String::new());
        output.extend(format_parse_errors(&capped_errors, errors_total));
    }
    Ok(ResultBuilder::new(details).text(wrap_untrusted_content(&output.join("\n"))).done())
}

impl AgentTool for AstGrepTool {
    fn name(&self) -> &str {
        "ast_grep"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": {"type": "string"},
                "pat": {"type": "string", "description": "ast pattern"},
                "paths": {"minItems": 1, "type": "array", "items": {"type": "string", "description": "file, directory, glob, or internal URL to search"}, "description": "files, directories, globs, or internal URLs to search"},
                "skip": {"default": 0, "description": "matches to skip", "type": "number"},
            },
            "required": ["pat", "paths"],
            "additionalProperties": false,
        })
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            if !self.enabled {
                return Err(ToolError::new("Tool \"ast_grep\" failed to load"));
            }
            execute_grep(args, ctx, self.display_mode().hash_lines).await
        })
    }
}

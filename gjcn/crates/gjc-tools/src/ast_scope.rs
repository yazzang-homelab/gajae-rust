//! `ast_grep`·`ast_edit`이 같이 쓰는 경로 범위 해석과 결과 글 도우미
//! (원본 `tools/path-utils.ts` `resolveToolSearchScope`, `file-recorder.ts`, `grouped-file-output.ts`, `render-utils.ts`).
//!
//! # 원본과 다른 점
//! - 내부 주소는 `local://`만 푼다. `artifact://`·`agent://`·`skill://`·`mcp://` 등은 내부 주소 라우터가 없어 그대로 경로로 본다.

use std::path::{Path, PathBuf};

use gjc_core::{ToolContext, ToolError};

use crate::path::{format_path_relative_to_cwd, has_glob_chars, scope_display};
use crate::search::{common_base_path, resolve_to_cwd};

/// 한 파일(또는 밑 경로) 단위의 검색 대상(원본 `ResolvedSearchTarget`).
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub base_path: String,
    pub glob: Option<String>,
}

/// 원본 `ToolScopeResolution`에서 두 도구가 쓰는 칸.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    pub search_path: String,
    pub scope_path: String,
    pub glob_filter: Option<String>,
    pub is_directory: bool,
    pub multi_targets: Option<Vec<Target>>,
}

/// 원본 `normalizePathLikeInput`: 앞뒤 공백을 지우고 바깥 큰따옴표를 벗긴다.
fn normalize_path_like_input(input: &str) -> String {
    let trimmed = crate::hashline::js_trim(input);
    match trimmed.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(inner) if trimmed.len() > 1 => inner.to_string(),
        _ => trimmed.to_string(),
    }
}

/// 원본 `parseSearchPath`: glob 글자가 처음 나오는 세그먼트 앞까지가 밑 경로다.
fn parse_search_path(file_path: &str) -> (String, Option<String>) {
    let normalized = file_path.replace('\\', "/");
    if !has_glob_chars(&normalized) {
        return (file_path.to_string(), None);
    }
    let segments: Vec<&str> = normalized.split('/').collect();
    let first = segments.iter().position(|s| has_glob_chars(s));
    match first {
        None | Some(0) => (".".to_string(), Some(normalized)),
        Some(i) => (segments[..i].join("/"), Some(segments[i..].join("/"))),
    }
}

fn path_exists(cwd: &Path, base: &str) -> Result<bool, ToolError> {
    match std::fs::metadata(resolve_to_cwd(cwd, base)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ToolError::new(e.to_string())),
    }
}

/// 원본 `path.relative(from, to)`(둘 다 절대·정규화된 경로).
fn relative_path(from: &Path, to: &Path) -> String {
    let a: Vec<_> = from.components().collect();
    let b: Vec<_> = to.components().collect();
    let shared = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = a[shared..].iter().map(|_| "..".to_string()).collect();
    parts.extend(b[shared..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

fn join_relative_glob(base: &str, glob: &str) -> String {
    let glob = glob.replace('\\', "/");
    let glob = glob.trim_start_matches('/');
    if base.is_empty() || base == "." {
        return glob.to_string();
    }
    let base = base.replace('\\', "/");
    format!("{}/{glob}", base.trim_end_matches('/'))
}

/// 원본 `buildBraceUnion`.
fn build_brace_union(patterns: &[String]) -> Option<String> {
    let mut unique: Vec<String> = Vec::new();
    for p in patterns {
        let p = crate::hashline::js_trim(&p.replace('\\', "/")).to_string();
        if !p.is_empty() && !unique.contains(&p) {
            unique.push(p);
        }
    }
    match unique.len() {
        0 => None,
        1 => unique.pop(),
        _ => Some(format!("{{{}}}", unique.join(","))),
    }
}

/// 원본 `combineSearchGlobs`.
fn combine_search_globs(prefix: Option<&str>, suffix: Option<&str>) -> Option<String> {
    match (prefix.filter(|s| !s.is_empty()), suffix.filter(|s| !s.is_empty())) {
        (None, s) => s.map(str::to_string),
        (p, None) => p.map(str::to_string),
        (Some(p), Some(s)) => Some(format!("{}/{}", p.trim_end_matches('/'), s.trim_start_matches('/'))),
    }
}

struct MultiPath {
    base_path: String,
    glob: Option<String>,
    scope_path: String,
    targets: Option<Vec<Target>>,
}

/// 원본 `resolveExplicitSearchPaths`(`suffixGlob` 없음): 여러 경로의 공통 밑 경로와 glob 합집합.
fn resolve_multi(cwd: &Path, items: &[String]) -> Result<Option<MultiPath>, ToolError> {
    let mut unique: Vec<String> = Vec::new();
    for item in items {
        if !unique.contains(item) {
            unique.push(item.clone());
        }
    }
    if unique.is_empty() {
        return Ok(None);
    }
    struct Parsed {
        glob: Option<String>,
        abs: PathBuf,
        is_dir: bool,
    }
    let mut parsed = Vec::new();
    for item in &unique {
        let (base, glob) = parse_search_path(item);
        let abs = resolve_to_cwd(cwd, &base);
        let meta = std::fs::metadata(&abs).map_err(|e| ToolError::new(e.to_string()))?;
        parsed.push(Parsed { glob, abs, is_dir: meta.is_dir() });
    }
    let abs_paths: Vec<PathBuf> = parsed.iter().map(|p| p.abs.clone()).collect();
    let common = common_base_path(&abs_paths);
    let patterns: Vec<String> = parsed
        .iter()
        .map(|item| {
            let rel = relative_path(&common, &crate::path::lexical_normalize(&item.abs));
            let rel = if rel.is_empty() { ".".to_string() } else { rel };
            if let Some(glob) = &item.glob {
                return join_relative_glob(&rel, glob);
            }
            if item.is_dir {
                return join_relative_glob(&rel, "**/*");
            }
            if rel == "." { item.abs.file_name().map_or_else(|| rel.clone(), |n| n.to_string_lossy().into_owned()) } else { rel }
        })
        .collect();
    let degenerate = common == Path::new("/") && parsed.len() > 1;
    let targets = degenerate.then(|| {
        parsed
            .iter()
            .map(|item| Target { base_path: item.abs.to_string_lossy().into_owned(), glob: item.glob.as_deref().and_then(|g| combine_search_globs(Some(g), None)) })
            .collect()
    });
    Ok(Some(MultiPath { base_path: common.to_string_lossy().into_owned(), glob: build_brace_union(&patterns), scope_path: scope_display(cwd, &unique), targets }))
}

/// 원본 `resolveToolSearchScope`.
pub(crate) fn resolve_scope(raw_paths: &[String], ctx: &ToolContext, internal_url_action: &str) -> Result<Scope, ToolError> {
    let cwd = ctx.cwd.as_path();
    let raw: Vec<String> = raw_paths.iter().map(|p| normalize_path_like_input(p)).collect();
    if raw.iter().any(String::is_empty) {
        return Err(ToolError::new("`paths` must contain non-empty paths or globs"));
    }
    let mut inputs = Vec::new();
    for item in raw {
        if !crate::local::is_local(&item) {
            inputs.push(item);
            continue;
        }
        if has_glob_chars(&item) {
            return Err(ToolError::new(format!("Glob patterns are not supported for internal URLs: {item}")));
        }
        let resolved = crate::local::resolve_local(ctx.scope.as_deref(), &crate::local::normalize_local_scheme(&item))
            .map_err(|_| ToolError::new(format!("Cannot {internal_url_action} internal URL without a backing file: {item}")))?;
        inputs.push(resolved.to_string_lossy().into_owned());
    }

    let mut effective = inputs.clone();
    if inputs.len() > 1 {
        let (mut valid, mut missing) = (Vec::new(), Vec::new());
        for item in &inputs {
            if path_exists(cwd, &parse_search_path(item).0)? { valid.push(item.clone()) } else { missing.push(item.clone()) }
        }
        if valid.is_empty() {
            return Err(ToolError::new(format!("Path not found: {}", missing.join(", "))));
        }
        effective = valid;
    }

    let (search_path, scope_path, glob_filter, multi_targets);
    if effective.len() == 1 {
        let (base, glob) = parse_search_path(effective.first().map_or(".", String::as_str));
        let resolved = resolve_to_cwd(cwd, &base);
        search_path = resolved.to_string_lossy().into_owned();
        glob_filter = glob;
        scope_path = format_path_relative_to_cwd(cwd, &search_path, false);
        multi_targets = None;
    } else {
        let Some(multi) = resolve_multi(cwd, &effective)? else {
            return Err(ToolError::new("`paths` must contain at least one path or glob"));
        };
        search_path = multi.base_path;
        glob_filter = if multi.targets.is_some() { None } else { multi.glob };
        multi_targets = multi.targets;
        scope_path = multi.scope_path;
    }
    let is_directory = match std::fs::metadata(&search_path) {
        Ok(meta) => meta.is_dir(),
        Err(_) => return Err(ToolError::new(format!("Path not found: {scope_path}"))),
    };
    Ok(Scope { search_path, scope_path, glob_filter, is_directory, multi_targets })
}

/// 원본 `formatResultPath`.
pub(crate) fn format_result_path(file_path: &str, is_directory: bool, base_path: &str, cwd: &Path) -> String {
    let clean = file_path.strip_prefix('/').unwrap_or(file_path);
    if is_directory {
        let joined = crate::path::lexical_normalize(&Path::new(base_path).join(clean));
        return format_path_relative_to_cwd(cwd, &joined.to_string_lossy(), false);
    }
    format_path_relative_to_cwd(cwd, base_path, false)
}

/// 원본 `path.relative(commonBase, path.resolve(base, rel))`를 `/`로 이은 것(다중 대상 재기준).
pub(crate) fn rebase_path(target_base: &str, change_path: &str, common_base: &str) -> String {
    let absolute = crate::path::lexical_normalize(&Path::new(target_base).join(change_path));
    relative_path(&crate::path::lexical_normalize(Path::new(common_base)), &absolute)
}

// ───────────────────────── 결과 글 ─────────────────────────

/// 원본 `PARSE_ERRORS_LIMIT`.
pub(crate) const PARSE_ERRORS_LIMIT: usize = 20;

/// 원본 `capParseErrors`: 중복을 빼고 앞 20개만 남기며 중복 제거 뒤 전체 수를 돌려준다.
pub(crate) fn cap_parse_errors(errors: Option<&[String]>) -> (Vec<String>, usize) {
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<String> = errors.unwrap_or_default().iter().filter(|e| seen.insert((*e).clone())).cloned().collect();
    let total = deduped.len();
    (deduped.into_iter().take(PARSE_ERRORS_LIMIT).collect(), total)
}

/// 원본 `formatParseErrors`.
pub(crate) fn format_parse_errors(errors: &[String], total: usize) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<&String> = errors.iter().filter(|e| seen.insert((*e).clone())).collect();
    if deduped.is_empty() {
        return Vec::new();
    }
    let capped: Vec<&&String> = deduped.iter().take(PARSE_ERRORS_LIMIT).collect();
    let header = if total > capped.len() { format!("Parse issues ({} / {total}):", capped.len()) } else { "Parse issues:".to_string() };
    std::iter::once(header).chain(capped.iter().map(|e| format!("- {e}"))).collect()
}

/// 원본 `formatCodeFrameLine`. `marker`는 `*`·`+`·`-`·`""`(문맥 줄은 번호만).
pub(crate) fn code_frame_line(marker: &str, line_number: usize, content: &str, width: usize) -> String {
    let n = line_number.to_string();
    let gutter = if marker.is_empty() { n } else { format!("{marker}{n}") };
    format!("{gutter:>pad$}│{content}", pad = width + 1)
}

/// 원본 `createFileRecorder`: 처음 본 순서로 중복 없이 모은다.
#[derive(Default)]
pub(crate) struct FileRecorder {
    pub list: Vec<String>,
}

impl FileRecorder {
    pub fn record(&mut self, relative: &str) {
        if !self.list.iter().any(|p| p == relative) {
            self.list.push(relative.to_string());
        }
    }
}

/// 한 파일 몫(원본 `GroupedFileSection`).
pub(crate) struct Section {
    pub header_suffix: String,
    pub model: Vec<String>,
    pub display: Vec<String>,
}

/// 원본 `formatGroupedFiles`: 디렉터리별로 묶는다(첫 등장 순서). 루트 파일은 `# name` 한 줄 머리.
pub(crate) fn format_grouped_files(files: &[String], mut render: impl FnMut(&str) -> Section) -> (Vec<String>, Vec<String>) {
    let mut by_dir: Vec<(String, Vec<&String>)> = Vec::new();
    for file in files {
        let dir = match Path::new(file).parent().map(|p| p.to_string_lossy().replace('\\', "/")) {
            Some(d) if !d.is_empty() => d,
            _ => ".".to_string(),
        };
        match by_dir.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, v)) => v.push(file),
            None => by_dir.push((dir, vec![file])),
        }
    }
    let base_name = |f: &str| Path::new(f).file_name().map_or_else(|| f.to_string(), |n| n.to_string_lossy().into_owned());
    let (mut model, mut display): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for (dir, dir_files) in &by_dir {
        if dir == "." {
            for file in dir_files {
                let section = render(file);
                if !model.is_empty() {
                    model.push(String::new());
                    display.push(String::new());
                }
                let header = format!("# {}{}", base_name(file), section.header_suffix);
                model.push(header.clone());
                model.extend(section.model);
                display.push(header);
                display.extend(section.display);
            }
            continue;
        }
        let sections: Vec<(&String, Section)> = dir_files.iter().map(|f| (*f, render(f))).collect();
        if !model.is_empty() {
            model.push(String::new());
            display.push(String::new());
        }
        let dir_header = format!("# {dir}/");
        model.push(dir_header.clone());
        display.push(dir_header);
        for (file, section) in sections {
            let header = format!("## {}{}", base_name(file), section.header_suffix);
            model.push(header.clone());
            model.extend(section.model);
            display.push(header);
            display.extend(section.display);
        }
    }
    (model, display)
}

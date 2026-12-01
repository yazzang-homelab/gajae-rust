//! 구조 검색(`ast_grep`)·치환(`ast_edit`)의 파일 단위 실행(원본 `crates/pi-natives/src/ast.rs`).
//!
//! 원본은 napi 바인딩이고 여기서는 같은 규칙을 일반 함수로 옮겼다. 파일 도구(`ast_grep`·`ast_edit`)가 넘기지 않는 선택(`lang`·`selector`·
//! `strictness`·`maxReplacements`·`timeoutMs`)은 옮기지 않았다: 도구는 늘 언어를 확장자에서 추론하고 엄격도는 smart, 제한 시간은 없다.
//! 파일 없이 메모리 소스를 검색하는 `ast_match`(TTSR `astCondition`이 쓴다)는 `lang`·`selector`·`strictness`를 받는다.
//!
//! 파일 후보는 원본 `fs_cache::build_walker`와 같다: 숨김 파일 포함, `.git`은 늘 제외, `node_modules`는 glob이 말하지 않으면 제외,
//! git 저장소 안에서만 `.gitignore`류 적용, 링크는 따라가지 않고 일반 파일만 모은다.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use ast_grep_core::{MatchStrictness, matcher::Pattern, source::Edit, tree_sitter::LanguageExt};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::{SupportLang, ops};

const DEFAULT_FIND_LIMIT: u32 = 50;

/// 취소 확인(원본 `CancelToken::heartbeat`). 취소됐으면 `Err`.
pub type Cancelled<'a> = &'a dyn Fn() -> bool;

fn heartbeat(cancelled: Cancelled<'_>) -> Result<(), String> {
    if cancelled() { Err("Operation aborted".to_string()) } else { Ok(()) }
}

/// 한 일치(원본 `AstFindMatch`).
#[derive(Debug, Clone)]
pub struct FindMatch {
    pub path: String,
    pub text: String,
    pub byte_start: u32,
    pub byte_end: u32,
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub meta_variables: Option<HashMap<String, String>>,
}

/// `ast_grep` 입력(원본 `AstFindOptions`에서 도구가 쓰는 칸).
#[derive(Debug, Clone, Default)]
pub struct FindOptions {
    pub patterns: Vec<String>,
    /// 이미 점검한 경로(앞뒤 공백을 지우지 않는다. 원본 `literalPath: true`).
    pub path: String,
    pub glob: Option<String>,
    pub offset: u32,
    pub limit: Option<u32>,
    pub include_meta: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FindResult {
    pub matches: Vec<FindMatch>,
    pub total_matches: u32,
    pub files_with_matches: u32,
    pub files_searched: u32,
    pub limit_reached: bool,
    pub parse_errors: Option<Vec<String>>,
}

/// 한 치환(원본 `AstReplaceChange`).
#[derive(Debug, Clone)]
pub struct ReplaceChange {
    pub path: String,
    pub before: String,
    pub after: String,
    pub byte_start: u32,
    pub byte_end: u32,
    pub deleted_length: u32,
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

#[derive(Debug, Clone)]
pub struct ReplaceFileChange {
    pub path: String,
    pub count: u32,
}

/// `ast_edit` 입력(원본 `AstReplaceOptions`에서 도구가 쓰는 칸).
#[derive(Debug, Clone, Default)]
pub struct ReplaceOptions {
    /// 패턴 → 치환 틀.
    pub rewrites: Vec<(String, String)>,
    pub path: String,
    pub glob: Option<String>,
    pub dry_run: bool,
    pub max_files: Option<u32>,
    pub fail_on_parse_error: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ReplaceResult {
    pub changes: Vec<ReplaceChange>,
    pub file_changes: Vec<ReplaceFileChange>,
    pub total_replacements: u32,
    pub files_touched: u32,
    pub files_searched: u32,
    pub applied: bool,
    pub limit_reached: bool,
    pub parse_errors: Option<Vec<String>>,
}

struct FileCandidate {
    absolute_path: PathBuf,
    display_path: String,
}

struct PendingFileChange {
    change: ReplaceChange,
    edit: Edit<String>,
}

fn to_u32(value: usize) -> u32 {
    value.min(u32::MAX as usize) as u32
}

// ───────────────────────── glob (원본 `glob_util`) ─────────────────────────

/// 짝이 안 맞는 `{`를 닫는다(`glob_util::fix_unclosed_braces`).
fn fix_unclosed_braces(pattern: String) -> String {
    let opens = pattern.chars().filter(|&c| c == '{').count();
    let closes = pattern.chars().filter(|&c| c == '}').count();
    if opens > closes {
        let mut fixed = pattern;
        for _ in 0..(opens - closes) {
            fixed.push('}');
        }
        fixed
    } else {
        pattern
    }
}

/// 비재귀 glob을 컴파일한다(`try_compile_glob(glob, false)`): 비었으면 `None`.
fn try_compile_glob(glob: Option<&str>) -> Result<Option<GlobSet>, String> {
    let Some(glob) = glob.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let pattern = fix_unclosed_braces(glob.replace('\\', "/"));
    let compiled = GlobBuilder::new(&pattern).literal_separator(true).build().map_err(|err| format!("Invalid glob pattern: {err}"))?;
    let mut builder = GlobSetBuilder::new();
    builder.add(compiled);
    builder.build().map(Some).map_err(|err| format!("Failed to build glob matcher: {err}"))
}

// ───────────────────────── 후보 파일 ─────────────────────────

fn contains_component(path: &Path, target: &str) -> bool {
    path.components().any(|component| component.as_os_str().to_str().is_some_and(|value| value == target))
}

/// 원본 `fs_cache::should_skip_path`.
fn should_skip_path(path: &Path, mentions_node_modules: bool) -> bool {
    contains_component(path, ".git") || (!mentions_node_modules && contains_component(path, "node_modules"))
}

fn normalize_search_path(path: &str) -> Result<PathBuf, String> {
    let raw = if path.is_empty() { "." } else { path };
    let candidate = PathBuf::from(raw);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        std::env::current_dir().map_err(|err| format!("Failed to resolve cwd: {err}"))?.join(candidate)
    };
    Ok(std::fs::canonicalize(&absolute).unwrap_or(absolute))
}

/// 원본 `fs_cache::build_walker`(`include_hidden`·`use_gitignore`는 늘 참, 링크는 따라가지 않는다).
fn build_walker(root: &Path, skip_node_modules: bool) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(move |entry| {
            let name = entry.file_name().to_str().unwrap_or_default();
            name != ".git" && !(skip_node_modules && name == "node_modules")
        })
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .ignore(true)
        .parents(true);
    builder
}

fn collect_candidates(path: &str, glob: Option<&str>, cancelled: Cancelled<'_>) -> Result<Vec<FileCandidate>, String> {
    let search_path = normalize_search_path(path)?;
    let metadata = std::fs::metadata(&search_path).map_err(|err| format!("Path not found: {err}"))?;
    if metadata.is_file() {
        let display_path = search_path
            .file_name()
            .and_then(|name| name.to_str())
            .map_or_else(|| search_path.to_string_lossy().into_owned(), ToString::to_string);
        return Ok(vec![FileCandidate { absolute_path: search_path, display_path }]);
    }
    if !metadata.is_dir() {
        return Err(format!("Search path must be a file or directory: {}", search_path.display()));
    }
    let glob_set = try_compile_glob(glob)?;
    let mentions_node_modules = glob.is_some_and(|value| value.contains("node_modules"));
    let mut files = Vec::new();
    for entry in build_walker(&search_path, !mentions_node_modules).build() {
        heartbeat(cancelled)?;
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let relative_path = entry.path().strip_prefix(&search_path).unwrap_or_else(|_| entry.path());
        if relative_path.as_os_str().is_empty() {
            continue;
        }
        let relative = relative_path.to_string_lossy().replace('\\', "/");
        if should_skip_path(Path::new(&relative), mentions_node_modules) {
            continue;
        }
        if let Some(set) = &glob_set
            && !set.is_match(&relative)
        {
            continue;
        }
        files.push(FileCandidate { absolute_path: search_path.join(&relative), display_path: relative });
    }
    files.sort_by(|a, b| a.display_path.cmp(&b.display_path));
    Ok(files)
}

// ───────────────────────── 패턴·언어 ─────────────────────────

fn normalize_pattern_list(patterns: Vec<String>) -> Result<Vec<String>, String> {
    let mut normalized = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in patterns {
        let pattern = raw.trim();
        if pattern.is_empty() {
            continue;
        }
        if seen.insert(pattern.to_string()) {
            normalized.push(pattern.to_string());
        }
    }
    if normalized.is_empty() {
        return Err("`patterns` is required and must include at least one non-empty pattern".to_string());
    }
    Ok(normalized)
}

fn normalize_rewrite_map(rewrites: Vec<(String, String)>) -> Result<Vec<(String, String)>, String> {
    if rewrites.iter().any(|(pattern, _)| pattern.is_empty()) {
        return Err("`rewrites` keys must be non-empty pattern strings".to_string());
    }
    if rewrites.is_empty() {
        return Err("`rewrites` is required and must include at least one pattern->rewrite mapping".to_string());
    }
    let mut normalized = rewrites;
    normalized.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(normalized)
}

/// napi `Error`를 글로 찍을 때의 꼴(`Display`는 `상태, 사유`). 던져서 JS로 가는 오류는 사유만 보이므로 글로 찍는 자리에서만 붙인다.
fn napi_display(reason: &str) -> String {
    format!("GenericFailure, {reason}")
}

fn compile_pattern(pattern: &str, lang: SupportLang) -> Result<Pattern, String> {
    ops::compile_pattern(pattern, None, &MatchStrictness::Smart, lang).map_err(|err| err.to_string())
}

fn resolve_language(file_path: &Path) -> Result<SupportLang, String> {
    ops::resolve_language(None, file_path).map_err(|err| err.to_string())
}

fn infer_single_replace_lang(candidates: &[FileCandidate], cancelled: Cancelled<'_>) -> Result<SupportLang, String> {
    let mut inferred: BTreeMap<&'static str, SupportLang> = BTreeMap::new();
    let mut unresolved = Vec::new();
    for candidate in candidates {
        heartbeat(cancelled)?;
        match resolve_language(&candidate.absolute_path) {
            Ok(language) => {
                inferred.insert(language.canonical_name(), language);
            }
            Err(err) => unresolved.push(format!("{}: {}", candidate.display_path, napi_display(&err))),
        }
    }
    if !unresolved.is_empty() {
        let details = unresolved.into_iter().map(|entry| format!("- {entry}")).collect::<Vec<_>>().join("\n");
        return Err(format!("`lang` is required for ast_edit when language cannot be inferred from all files:\n{details}"));
    }
    if inferred.is_empty() {
        return Err("`lang` is required for ast_edit when no files match path/glob".to_string());
    }
    if inferred.len() > 1 {
        return Err(format!("`lang` is required for ast_edit when path/glob resolves to multiple languages: {}", inferred.keys().copied().collect::<Vec<_>>().join(", ")));
    }
    Ok(inferred.into_values().next().expect("non-empty inferred set"))
}

fn apply_edits(content: &str, edits: &[Edit<String>]) -> Result<String, String> {
    ops::apply_edits(content, edits).map_err(|err| err.to_string())
}

fn is_supported_file(file_path: &Path) -> bool {
    ops::is_supported_file(file_path, None)
}

// ───────────────────────── ast_grep ─────────────────────────

struct CompiledFindPattern {
    pattern: String,
    compiled_by_lang: HashMap<String, Pattern>,
    compile_errors_by_lang: HashMap<String, String>,
}

struct ResolvedCandidate {
    candidate: FileCandidate,
    language: Option<SupportLang>,
    language_error: Option<String>,
}

/// 원본 `ast_grep`: 후보 파일마다 언어를 추론해 패턴을 언어별로 컴파일하고 일치를 모아 정렬한다.
pub fn ast_grep(options: FindOptions, cancelled: Cancelled<'_>) -> Result<FindResult, String> {
    let FindOptions { patterns, path, glob, offset, limit, include_meta } = options;
    let normalized_limit = limit.unwrap_or(DEFAULT_FIND_LIMIT).max(1);
    let normalized_offset = offset;
    let patterns = normalize_pattern_list(patterns)?;
    let candidates: Vec<_> = collect_candidates(&path, glob.as_deref(), cancelled)?.into_iter().filter(|candidate| is_supported_file(&candidate.absolute_path)).collect();

    let mut resolved_candidates = Vec::with_capacity(candidates.len());
    let mut languages: HashMap<String, SupportLang> = HashMap::new();
    for candidate in candidates {
        heartbeat(cancelled)?;
        match resolve_language(&candidate.absolute_path) {
            Ok(language) => {
                languages.entry(language.canonical_name().to_string()).or_insert(language);
                resolved_candidates.push(ResolvedCandidate { candidate, language: Some(language), language_error: None });
            }
            Err(err) => resolved_candidates.push(ResolvedCandidate { candidate, language: None, language_error: Some(napi_display(&err)) }),
        }
    }

    let mut compiled_patterns = Vec::with_capacity(patterns.len());
    for pattern in &patterns {
        heartbeat(cancelled)?;
        let mut compiled_by_lang = HashMap::with_capacity(languages.len());
        let mut compile_errors_by_lang = HashMap::new();
        for (lang_key, &language) in &languages {
            heartbeat(cancelled)?;
            match compile_pattern(pattern, language) {
                Ok(compiled) => {
                    compiled_by_lang.insert(lang_key.clone(), compiled);
                }
                Err(err) => {
                    compile_errors_by_lang.insert(lang_key.clone(), napi_display(&err));
                }
            }
        }
        compiled_patterns.push(CompiledFindPattern { pattern: pattern.clone(), compiled_by_lang, compile_errors_by_lang });
    }
    let files_searched = to_u32(resolved_candidates.len());

    let mut all_matches = Vec::new();
    let mut parse_errors = Vec::new();
    let mut total_matches = 0u32;
    let mut files_with_matches = BTreeSet::new();
    for resolved in resolved_candidates {
        heartbeat(cancelled)?;
        let ResolvedCandidate { candidate, language, language_error } = resolved;
        if let Some(error) = language_error.as_deref() {
            for compiled in &compiled_patterns {
                parse_errors.push(format!("{}: {}: {error}", compiled.pattern, candidate.display_path));
            }
            continue;
        }
        let Some(language) = language else { continue };
        let lang_key = language.canonical_name();
        let source = match std::fs::read_to_string(&candidate.absolute_path) {
            Ok(source) => source,
            Err(err) => {
                for compiled in &compiled_patterns {
                    parse_errors.push(format!("{}: {}: {err}", compiled.pattern, candidate.display_path));
                }
                continue;
            }
        };
        let mut runnable_patterns: Vec<&Pattern> = Vec::new();
        for compiled in &compiled_patterns {
            heartbeat(cancelled)?;
            if let Some(error) = compiled.compile_errors_by_lang.get(lang_key) {
                parse_errors.push(format!("{}: {}: {error}", compiled.pattern, candidate.display_path));
                continue;
            }
            if let Some(pattern) = compiled.compiled_by_lang.get(lang_key) {
                runnable_patterns.push(pattern);
            }
        }
        if runnable_patterns.is_empty() {
            continue;
        }
        let ast = language.ast_grep(source);
        if ast.root().dfs().any(|node| node.is_error()) {
            parse_errors.push(format!("{}: parse error (syntax tree contains error nodes)", candidate.display_path));
        }
        for pattern in runnable_patterns {
            heartbeat(cancelled)?;
            for matched in ast.root().find_all(pattern.clone()) {
                heartbeat(cancelled)?;
                total_matches = total_matches.saturating_add(1);
                let range = matched.range();
                let start = matched.start_pos();
                let end = matched.end_pos();
                let meta_variables = if include_meta { Some(HashMap::<String, String>::from(matched.get_env().clone())) } else { None };
                all_matches.push(FindMatch {
                    path: candidate.display_path.clone(),
                    text: matched.text().into_owned(),
                    byte_start: to_u32(range.start),
                    byte_end: to_u32(range.end),
                    start_line: to_u32(start.line().saturating_add(1)),
                    start_column: to_u32(start.column(matched.get_node()).saturating_add(1)),
                    end_line: to_u32(end.line().saturating_add(1)),
                    end_column: to_u32(end.column(matched.get_node()).saturating_add(1)),
                    meta_variables,
                });
                files_with_matches.insert(candidate.display_path.clone());
            }
        }
    }

    all_matches.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then(left.start_line.cmp(&right.start_line))
            .then(left.start_column.cmp(&right.start_column))
            .then(left.end_line.cmp(&right.end_line))
            .then(left.end_column.cmp(&right.end_column))
            .then(left.byte_start.cmp(&right.byte_start))
            .then(left.byte_end.cmp(&right.byte_end))
    });
    let visible_matches = all_matches.into_iter().skip(normalized_offset as usize).collect::<Vec<_>>();
    let limit_reached = visible_matches.len() > normalized_limit as usize;
    let matches = visible_matches.into_iter().take(normalized_limit as usize).collect::<Vec<_>>();
    Ok(FindResult {
        matches,
        total_matches,
        files_with_matches: to_u32(files_with_matches.len()),
        files_searched,
        limit_reached,
        parse_errors: (!parse_errors.is_empty()).then_some(parse_errors),
    })
}

// ───────────────────────── ast_match ─────────────────────────

/// `ast_match` 입력(원본 `AstMatchOptions`에서 제한 시간·취소 핸들을 뺀 것; 취소는 `cancelled` 인자).
#[derive(Debug, Clone, Default)]
pub struct MatchOptions {
    /// 검색할 소스(메모리에서 파싱하고 디스크는 읽지 않는다).
    pub source: String,
    /// 소스 언어(필수): 별칭(`ts`·`rust`) 또는 확장자(`scss`).
    pub lang: String,
    /// OR로 묶는 패턴들.
    pub patterns: Vec<String>,
    pub selector: Option<String>,
    /// 비면 smart.
    pub strictness: Option<ops::AstMatchStrictness>,
    pub limit: Option<u32>,
    pub offset: u32,
    pub include_meta: bool,
}

/// `ast_match` 결과(원본 `AstMatchResult`). 일치의 `path`는 늘 빈 글이다.
#[derive(Debug, Clone, Default)]
pub struct MatchResult {
    pub matches: Vec<FindMatch>,
    pub total_matches: u32,
    pub limit_reached: bool,
    pub parse_errors: Option<Vec<String>>,
}

/// 원본 `resolve_match_lang`: 별칭, 아니면 경로 확장자와 같은 방식으로 푼 확장자(`scss` → CSS).
fn resolve_match_lang(value: &str) -> Result<SupportLang, String> {
    ops::resolve_supported_lang(value).map_err(|err| err.to_string()).or_else(|err| {
        let ext = value.trim_start_matches('.');
        SupportLang::from_path(Path::new(&format!("file.{ext}"))).ok_or(err)
    })
}

/// 원본 `has_parse_error`: 복구가 오류 노드 없이 빠진 토큰만 넣을 수도 있어 `missing`도 본다.
fn has_parse_error(ast: &ast_grep_core::AstGrep<ast_grep_core::tree_sitter::StrDoc<SupportLang>>) -> bool {
    ast.root().dfs().any(|node| node.is_error() || node.is_missing())
}

/// 원본 `error_node_warning`: 컴파일은 됐지만 패턴 자체의 구문 트리가 ERROR 노드인 패턴의 경고(한 줄, 폭 48칸 미리보기).
fn error_node_warning(pattern: &str, compiled: &Pattern, language: SupportLang) -> Option<String> {
    compiled.has_error().then(|| {
        let mut preview = String::new();
        let mut width = 0;
        for ch in pattern.chars() {
            let escaped = ch.is_control() || (ch.is_whitespace() && ch != ' ');
            let char_width = if escaped { ch.escape_unicode().count() } else { gjc_unicode::width_char(ch).max(1) };
            if width + char_width > 48 {
                preview.push('…');
                break;
            }
            if escaped {
                preview.extend(ch.escape_unicode());
            } else {
                preview.push(ch);
            }
            width += char_width;
        }
        format!("{preview}: pattern is not valid {} on its own (contains an ERROR node); matches may be missing or unexpected", language.canonical_name())
    })
}

/// 원본 `ast_match`: 메모리 소스에 패턴들을 대어 일치를 정렬·쪽 나눠 돌려준다.
pub fn ast_match(options: MatchOptions, cancelled: Cancelled<'_>) -> Result<MatchResult, String> {
    let MatchOptions { source, lang, patterns, selector, strictness, limit, offset, include_meta } = options;
    let normalized_limit = limit.unwrap_or(DEFAULT_FIND_LIMIT).max(1);
    let patterns = normalize_pattern_list(patterns)?;
    let strictness = ops::resolve_strictness(strictness);
    let lang = lang.trim();
    if lang.is_empty() {
        return Err("`lang` is required for ast_match".to_string());
    }
    let language = resolve_match_lang(lang)?;

    let mut parse_errors = Vec::new();
    let mut compiled_patterns = Vec::with_capacity(patterns.len());
    for pattern in &patterns {
        heartbeat(cancelled)?;
        match ops::compile_pattern(pattern, selector.as_deref(), &strictness, language) {
            Ok(compiled) => {
                parse_errors.extend(error_node_warning(pattern, &compiled, language));
                compiled_patterns.push(compiled);
            }
            Err(err) => parse_errors.push(format!("{pattern}: {err}")),
        }
    }

    let mut found = Vec::new();
    let mut total_matches = 0u32;
    if !compiled_patterns.is_empty() {
        let ast = language.ast_grep(&source);
        if has_parse_error(&ast) {
            parse_errors.push("parse error (syntax tree contains error nodes)".to_string());
        }
        for pattern in &compiled_patterns {
            heartbeat(cancelled)?;
            for matched in ast.root().find_all(pattern.clone()) {
                heartbeat(cancelled)?;
                total_matches = total_matches.saturating_add(1);
                let range = matched.range();
                let start = matched.start_pos();
                let end = matched.end_pos();
                found.push(FindMatch {
                    path: String::new(),
                    text: matched.text().into_owned(),
                    byte_start: to_u32(range.start),
                    byte_end: to_u32(range.end),
                    start_line: to_u32(start.line().saturating_add(1)),
                    start_column: to_u32(start.column(matched.get_node()).saturating_add(1)),
                    end_line: to_u32(end.line().saturating_add(1)),
                    end_column: to_u32(end.column(matched.get_node()).saturating_add(1)),
                    meta_variables: if include_meta { Some(HashMap::<String, String>::from(matched.get_env().clone())) } else { None },
                });
            }
        }
    }
    // 정렬 키는 원본 `AstFindOrderKey`: 위치 순, 같으면 찾은 차례(안정 정렬이 그 마지막 키를 대신한다).
    found.sort_by(|a, b| {
        a.start_line
            .cmp(&b.start_line)
            .then(a.start_column.cmp(&b.start_column))
            .then(a.end_line.cmp(&b.end_line))
            .then(a.end_column.cmp(&b.end_column))
            .then(a.byte_start.cmp(&b.byte_start))
            .then(a.byte_end.cmp(&b.byte_end))
    });
    let visible: Vec<FindMatch> = found.into_iter().skip(offset as usize).collect();
    let limit_reached = visible.len() > normalized_limit as usize;
    let matches = visible.into_iter().take(normalized_limit as usize).collect();
    Ok(MatchResult { matches, total_matches, limit_reached, parse_errors: (!parse_errors.is_empty()).then_some(parse_errors) })
}

// ───────────────────────── ast_edit ─────────────────────────

/// 원본 `ast_edit`: 후보 파일 하나의 언어로 모든 규칙을 컴파일하고, 파일마다 치환을 모아 `dry_run`이 아니면 쓴다.
pub fn ast_edit(options: ReplaceOptions, cancelled: Cancelled<'_>) -> Result<ReplaceResult, String> {
    let ReplaceOptions { rewrites, path, glob, dry_run, max_files, fail_on_parse_error } = options;
    let rewrite_rules = normalize_rewrite_map(rewrites)?;
    let max_files = max_files.unwrap_or(u32::MAX).max(1);

    let candidates: Vec<_> = collect_candidates(&path, glob.as_deref(), cancelled)?.into_iter().filter(|candidate| is_supported_file(&candidate.absolute_path)).collect();
    let language = infer_single_replace_lang(&candidates, cancelled)?;
    let mut parse_errors = Vec::new();
    let mut compiled_rules = Vec::new();
    for (pattern, rewrite) in rewrite_rules {
        heartbeat(cancelled)?;
        match compile_pattern(&pattern, language) {
            Ok(compiled) => compiled_rules.push((pattern, rewrite, compiled)),
            Err(err) => {
                if fail_on_parse_error {
                    return Err(err);
                }
                parse_errors.push(format!("{pattern}: {}", napi_display(&err)));
            }
        }
    }
    if compiled_rules.is_empty() {
        return Ok(ReplaceResult {
            files_searched: to_u32(candidates.len()),
            applied: !dry_run,
            parse_errors: (!parse_errors.is_empty()).then_some(parse_errors),
            ..ReplaceResult::default()
        });
    }

    let mut changes = Vec::new();
    let mut file_counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut files_touched = 0u32;
    let mut limit_reached = false;
    for candidate in &candidates {
        heartbeat(cancelled)?;
        let source = match std::fs::read_to_string(&candidate.absolute_path) {
            Ok(source) => source,
            Err(err) => {
                if fail_on_parse_error {
                    return Err(format!("{}: {err}", candidate.display_path));
                }
                parse_errors.push(format!("{}: {err}", candidate.display_path));
                continue;
            }
        };
        let ast = language.ast_grep(&source);
        if ast.root().dfs().any(|node| node.is_error()) {
            let parse_issue = format!("{}: parse error (syntax tree contains error nodes)", candidate.display_path);
            if fail_on_parse_error {
                return Err(parse_issue);
            }
            parse_errors.push(parse_issue);
            continue;
        }

        let mut file_changes = Vec::new();
        for (_pattern, rewrite, compiled) in &compiled_rules {
            for matched in ast.root().find_all(compiled.clone()) {
                heartbeat(cancelled)?;
                let edit = matched.replace_by(rewrite.as_str());
                let range = matched.range();
                let start = matched.start_pos();
                let end = matched.end_pos();
                let after = String::from_utf8(edit.inserted_text.clone()).map_err(|err| format!("{}: replacement text is not valid UTF-8: {err}", candidate.display_path))?;
                file_changes.push(PendingFileChange {
                    change: ReplaceChange {
                        path: candidate.display_path.clone(),
                        before: matched.text().into_owned(),
                        after,
                        byte_start: to_u32(range.start),
                        byte_end: to_u32(range.end),
                        deleted_length: to_u32(edit.deleted_length),
                        start_line: to_u32(start.line().saturating_add(1)),
                        start_column: to_u32(start.column(matched.get_node()).saturating_add(1)),
                        end_line: to_u32(end.line().saturating_add(1)),
                        end_column: to_u32(end.column(matched.get_node()).saturating_add(1)),
                    },
                    edit,
                });
            }
        }
        if file_changes.is_empty() {
            continue;
        }
        if files_touched >= max_files {
            limit_reached = true;
            break;
        }
        files_touched = files_touched.saturating_add(1);
        file_counts.insert(candidate.display_path.clone(), to_u32(file_changes.len()));

        if !dry_run {
            let edits: Vec<Edit<String>> = file_changes
                .iter()
                .map(|entry| Edit { position: entry.edit.position, deleted_length: entry.edit.deleted_length, inserted_text: entry.edit.inserted_text.clone() })
                .collect();
            let output = apply_edits(&source, &edits)?;
            if output != source {
                std::fs::write(&candidate.absolute_path, output).map_err(|err| format!("Failed to write {}: {err}", candidate.display_path))?;
            }
        }
        changes.extend(file_changes.into_iter().map(|entry| entry.change));
    }

    let file_changes = file_counts.into_iter().map(|(path, count)| ReplaceFileChange { path, count }).collect::<Vec<_>>();
    Ok(ReplaceResult {
        file_changes,
        total_replacements: to_u32(changes.len()),
        files_touched,
        files_searched: to_u32(candidates.len()),
        applied: !dry_run,
        limit_reached,
        parse_errors: (!parse_errors.is_empty()).then_some(parse_errors),
        changes,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn never() -> bool {
        false
    }

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("임시 폴더");
        for (rel, text) in files {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().expect("부모")).expect("폴더");
            fs::write(path, text).expect("파일");
        }
        dir
    }

    #[test]
    fn 글로브_별표는_바로_아래만_이중별표는_하위까지() {
        let dir = tree(&[("a.ts", "const a = 1;\n"), ("nested/b.ts", "const b = 2;\n")]);
        let root = dir.path().to_string_lossy().into_owned();
        let names = |glob: &str| collect_candidates(&root, Some(glob), &never).expect("후보").into_iter().map(|f| f.display_path).collect::<Vec<_>>();
        assert_eq!(names("*.ts"), ["a.ts"]);
        assert_eq!(names("**/*.ts"), ["a.ts", "nested/b.ts"]);
    }

    #[test]
    fn 한_언어면_추론하고_섞이면_거절한다() {
        let dir = tree(&[("a.ts", "const a = 1;\n"), ("b.rs", "fn main() {}\n")]);
        let root = dir.path().to_string_lossy().into_owned();
        let ts = collect_candidates(&root, Some("**/*.ts"), &never).expect("후보");
        assert_eq!(infer_single_replace_lang(&ts, &never).expect("추론"), SupportLang::TypeScript);
        let all = collect_candidates(&root, None, &never).expect("후보");
        assert!(infer_single_replace_lang(&all, &never).expect_err("섞임").contains("multiple languages: rust, typescript"));
    }

    #[test]
    fn 겹치는_치환은_거절하고_같은_치환은_합친다() {
        let one = |position, len, text: &str| Edit::<String> { position, deleted_length: len, inserted_text: text.as_bytes().to_vec() };
        assert_eq!(apply_edits("const answer = 41;", &[one(6, 6, "value"), one(15, 2, "42")]).expect("적용"), "const value = 42;");
        assert!(apply_edits("abcdef", &[one(1, 3, "x"), one(2, 1, "y")]).is_err());
    }

    #[test]
    fn 검색은_정렬하고_쪽수를_나누며_메타를_싣는다() {
        let dir = tree(&[("b.ts", "foo(1);\nfoo(2);\n"), ("a.ts", "foo(3);\n")]);
        let root = dir.path().to_string_lossy().into_owned();
        let opts = |offset, limit| FindOptions { patterns: vec!["foo($A)".into()], path: root.clone(), offset, limit, include_meta: true, ..FindOptions::default() };
        let all = ast_grep(opts(0, None), &never).expect("검색");
        assert_eq!((all.total_matches, all.files_with_matches, all.files_searched), (3, 2, 2));
        assert_eq!(all.matches.iter().map(|m| (m.path.as_str(), m.start_line)).collect::<Vec<_>>(), [("a.ts", 1), ("b.ts", 1), ("b.ts", 2)]);
        assert_eq!(all.matches[0].meta_variables.as_ref().and_then(|m| m.get("A")).map(String::as_str), Some("3"));
        let page = ast_grep(opts(1, Some(1)), &never).expect("쪽");
        assert_eq!((page.matches.len(), page.limit_reached), (1, true));
    }

    #[test]
    fn 메모리_소스를_언어_별칭이나_확장자로_검색한다() {
        let opts = |lang: &str, source: &str| MatchOptions { source: source.into(), lang: lang.into(), patterns: vec!["console.log($$$)".into()], limit: Some(1), ..MatchOptions::default() };
        let hit = ast_match(opts("ts", "const a = 1;\nconsole.log(a, 2);\n"), &never).expect("검색");
        assert_eq!((hit.total_matches, hit.matches.len(), hit.matches[0].start_line), (1, 1, 2));
        assert!(hit.parse_errors.is_none());
        assert_eq!(ast_match(opts("TSX", "console.log(1);"), &never).expect("확장자 별칭").total_matches, 1);
        let none = ast_match(opts("ts", "const a = console.warn(1);"), &never).expect("검색");
        assert_eq!(none.total_matches, 0);
        assert!(ast_match(opts("  ", "x"), &never).expect_err("언어 없음").contains("`lang` is required"));
        assert!(ast_match(MatchOptions { patterns: vec![" ".into()], ..opts("ts", "x") }, &never).expect_err("패턴 없음").contains("`patterns` is required"));
    }

    #[test]
    fn 소스에_오류_노드가_있으면_알리되_일치는_센다() {
        let r = ast_match(MatchOptions { source: "foo(1);\nlet = ;\n".into(), lang: "ts".into(), patterns: vec!["foo($A)".into()], ..MatchOptions::default() }, &never).expect("검색");
        assert_eq!(r.total_matches, 1);
        assert!(r.parse_errors.expect("오류").iter().any(|e| e == "parse error (syntax tree contains error nodes)"));
    }

    #[test]
    fn 치환은_미리보기에서는_쓰지_않고_적용에서는_쓴다() {
        let dir = tree(&[("a.ts", "foo(1);\nfoo(2);\n")]);
        let root = dir.path().to_string_lossy().into_owned();
        let opts = |dry_run| ReplaceOptions { rewrites: vec![("foo($A)".into(), "bar($A)".into())], path: root.clone(), dry_run, ..ReplaceOptions::default() };
        let preview = ast_edit(opts(true), &never).expect("미리보기");
        assert_eq!((preview.total_replacements, preview.files_touched, preview.applied), (2, 1, false));
        assert_eq!(fs::read_to_string(dir.path().join("a.ts")).expect("읽기"), "foo(1);\nfoo(2);\n");
        let applied = ast_edit(opts(false), &never).expect("적용");
        assert!(applied.applied);
        assert_eq!(fs::read_to_string(dir.path().join("a.ts")).expect("읽기"), "bar(1);\nbar(2);\n");
    }

    #[test]
    fn 오류_노드가_있는_파일은_치환에서_빼고_알린다() {
        let dir = tree(&[("a.ts", "foo(1);\nlet = ;\n")]);
        let root = dir.path().to_string_lossy().into_owned();
        let result = ast_edit(ReplaceOptions { rewrites: vec![("foo($A)".into(), "bar($A)".into())], path: root, dry_run: true, ..ReplaceOptions::default() }, &never).expect("치환");
        assert_eq!(result.total_replacements, 0);
        assert_eq!(result.parse_errors.expect("오류")[0], "a.ts: parse error (syntax tree contains error nodes)");
    }
}

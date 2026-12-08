//! search 도구: 정규식으로 파일 내용을 검색한다(원본 `tools/search.ts`, 내부 이름 grep).
//!
//! 파일 순회는 `ignore`, 정규식은 `regex`, 줄 경계·리터럴 사전 필터는 `gjc_hot`을 쓴다.
//! 파일별 검색은 스레드로 병렬 처리하되 결과는 파일 경로 순으로 모아 출력이 결정적이다.
//!
//! 줄 모으기는 원본 네이티브 grep(`crates/pi-natives/src/grep.rs`, grep-searcher)의 규칙을 따른다:
//! - 줄 끝 공백을 지우고, 1024바이트를 넘는 줄은 1021바이트(글자 경계)에서 자르고 `...`을 붙인다(`truncate_line`).
//! - 앞 문맥은 앞선 일치의 뒤 문맥이 이미 낸 줄을 다시 내지 않고, 뒤 문맥은 다음 일치 줄 앞에서 멈춘다.
//!   파일별 한도로 잘린 다음 일치도 뒤 문맥을 멈추게 한다(원본은 한도 없이 모은 뒤 목록을 자른다).
//! - 여러 줄 패턴의 일치는 걸친 줄을 한 항목으로 묶고 줄 번호는 첫 줄이다. 바로 다음 줄에서 시작하는 일치도 같은 항목으로 합친다.
//! - 정규식이 틀리면 중괄호를 글자로 바꾸고(`sanitize_braces`), `regex`가 거절한 패턴은 역추적 엔진으로,
//!   괄호 오류면 괄호를 글자로 바꿔 다시 해 보고, 그래도 안 되면 패턴 전체를 글자 그대로 찾는다(`build_matcher`).
//!
//! # 원본과 다른 점
//! - 원본의 둘째 엔진은 PCRE2(`grep-pcre2`)이고 여기서는 `fancy-regex`다. 둘러보기(lookaround)·역참조·원자 그룹·
//!   소유 수량자는 둘 다 받지만 문법이 완전히 같지는 않다(재귀 `(?R)`, `\K`의 세부, 콜아웃 등은 대조하지 않았다).
//!   역추적 한도를 넘긴 줄·파일은 일치가 없는 것으로 친다.
//!
//! - 전체 일치 수 상한(`INTERNAL_TOTAL_CAP` 2000): 원본 네이티브 grep은 찾기 대상(경로 인자)마다 파일 순서대로 일치를
//!   2000개까지만 내고(`aggregate_parallel_results`) 나머지 파일은 버린다. 2000개에 닿으면 `limitReached`라 `truncated`다.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};

use crate::meta::{Direction, ResultBuilder, TruncationOptions};
use crate::path::{clean_pattern, display_path, expand_path, format_path_relative_to_cwd, has_top_level_comma, lexical_normalize, parse_find_pattern, resolve_path, scope_display};
use crate::prompt_text::wrap_untrusted_content;
use crate::trunc::{DEFAULT_MAX_BYTES, truncate_head};
use crate::truncate::LineIndex;
use crate::walk::{WalkOpts, clamp_timeout, collect_files, compile_glob};
use crate::{format_match_line, join_err, seconds_text};

const DESCRIPTION: &str = include_str!("../prompts/search.md");

const DEFAULT_FILE_LIMIT: usize = 20;
const MULTI_FILE_PER_FILE_MATCHES: usize = 20;
const SINGLE_FILE_MATCHES: usize = 200;
/// 원본 `INTERNAL_TOTAL_CAP`: 찾기 대상 하나에서 네이티브 grep이 내는 일치 수 상한.
const INTERNAL_TOTAL_CAP: usize = 2000;
const CONTEXT_BEFORE: usize = 1;
const CONTEXT_AFTER: usize = 3;
/// 원본 `DEFAULT_MAX_COLUMN`.
const MAX_COLUMN: usize = 1024;
const DEFAULT_TIMEOUT_SECS: f64 = 5.0;
/// 이보다 큰 파일은 건너뛴다.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8192;

/// `search` 도구.
#[derive(Debug, Default, Clone)]
pub struct SearchTool {
    /// 세션의 edit 모드 상태. 없으면 기본(줄 번호 없음) 표시를 쓴다.
    pub ctx: Option<std::sync::Arc<crate::edit_mode::EditModeContext>>,
}

impl SearchTool {
    /// 지금의 표시 모드(`resolveFileDisplayMode`).
    fn display_mode(&self) -> crate::edit_mode::FileDisplayMode {
        match &self.ctx {
            Some(ctx) => ctx.display(crate::edit_mode::DisplayOptions::default()),
            None => crate::edit_mode::FileDisplayMode::new(false),
        }
    }
}

struct Params {
    pattern: String,
    paths: Vec<String>,
    ignore_case: bool,
    gitignore: bool,
    skip: usize,
    timeout: f64,
}

fn parse_params(args: &Value) -> Result<Params, ToolError> {
    // 원본 `tools/search.ts:297`: 패턴 앞뒤 공백을 지운다(JS `trim`).
    let pattern = args.get("pattern").and_then(Value::as_str).ok_or_else(|| ToolError::new("Missing required parameter: pattern"))?;
    let pattern = pattern.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if pattern.is_empty() {
        return Err(ToolError::new("Pattern must not be empty"));
    }
    let skip = match args.get("skip").and_then(Value::as_f64) {
        None => 0,
        Some(s) if s.is_finite() && s >= 0.0 => s.floor() as usize,
        Some(_) => return Err(ToolError::new("Skip must be a non-negative number")),
    };
    let mut paths = Vec::new();
    match args.get("paths") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) => {
            for v in a {
                let s = v.as_str().ok_or_else(|| ToolError::new("`paths` must contain only strings"))?;
                if has_top_level_comma(s) {
                    return Err(ToolError::new("paths is an array — pass [\"a\", \"b\"] not [\"a,b\"]"));
                }
                let c = clean_pattern(s);
                if !c.is_empty() {
                    paths.push(c);
                }
            }
        }
        Some(_) => return Err(ToolError::new("`paths` must be an array of strings")),
    }
    if paths.is_empty() {
        paths.push(".".to_string());
    }
    Ok(Params {
        pattern: pattern.to_string(),
        paths,
        ignore_case: args.get("i").and_then(Value::as_bool).unwrap_or(false),
        gitignore: args.get("gitignore").and_then(Value::as_bool).unwrap_or(true),
        skip,
        timeout: args.get("timeout").and_then(Value::as_f64).filter(|t| t.is_finite()).unwrap_or(DEFAULT_TIMEOUT_SECS),
    })
}

/// 한 파일의 검색 결과: `(1 기반 줄 번호, 줄 텍스트, 매치 여부)` 목록. 여러 줄 일치의 글은 걸친 줄을 `\n`으로 이은 것이다.
struct FileHits {
    rows: Vec<(usize, String, bool)>,
    match_count: usize,
    capped: bool,
    line_truncated: bool,
    /// 파일별 한도와 무관한 일치 수(`INTERNAL_TOTAL_CAP`+1에서 세기를 멈춘다). 전체 상한 계산에 쓴다.
    total: usize,
}

/// 일치 항목 모으기: 파일별 한도(`cap`)까지 남기고, 그 뒤로는 전체 상한 판정을 위해 `INTERNAL_TOTAL_CAP`+1개까지 세기만 한다.
struct Blocks {
    kept: Vec<(usize, usize)>,
    cap: usize,
    /// 한도 때문에 버린 첫 일치의 줄. 마지막으로 남긴 일치의 뒤 문맥이 여기서 멈춘다.
    next_excluded: Option<usize>,
    /// 남기지 않고 센 일치 수.
    extra: usize,
    /// 마지막 일치(남겼든 아니든)의 끝 줄. 여러 줄 모드에서 다음 일치가 이 줄이나 바로 다음 줄에서 시작하면 합친다.
    last_end: Option<usize>,
    multiline: bool,
}

impl Blocks {
    fn new(cap: usize, multiline: bool) -> Self {
        Self { kept: Vec::new(), cap, next_excluded: None, extra: 0, last_end: None, multiline }
    }

    fn total(&self) -> usize {
        self.kept.len() + self.extra
    }

    /// 일치 하나를 더한다. 더 셀 필요가 없으면 거짓.
    fn push(&mut self, first: usize, last: usize) -> bool {
        // grep-searcher의 여러 줄 모드는 일치를 줄 경계(끝 줄바꿈 포함)까지 넓힌 뒤, 다음 일치의 넓힌 시작이
        // 앞 범위 끝(= 다음 줄 시작) 이하이면 한 항목으로 합친다. 그래서 걸친 줄뿐 아니라 바로 다음 줄에서 시작해도 합친다.
        if self.multiline
            && let Some(end) = self.last_end
            && first <= end + 1
        {
            self.last_end = Some(end.max(last));
            if self.extra == 0
                && let Some(prev) = self.kept.last_mut()
            {
                prev.1 = prev.1.max(last);
            }
            return true;
        }
        self.last_end = Some(last);
        if self.kept.len() < self.cap {
            self.kept.push((first, last));
        } else {
            if self.extra == 0 {
                self.next_excluded = Some(first);
            }
            self.extra += 1;
        }
        self.total() <= INTERNAL_TOTAL_CAP
    }
}

fn is_literal(p: &str) -> bool {
    !p.chars().any(|c| "\\.+*?()|[]{}^$\n".contains(c))
}

/// 원본 `find_valid_repetition`: `{N}`·`{N,}`·`{N,M}` 꼴이면 닫는 `}`의 위치.
fn find_valid_repetition(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let digits = |from: usize| bytes.get(from..).map_or(0, |rest| rest.iter().take_while(|b| b.is_ascii_digit()).count());
    let first = digits(i);
    if first == 0 {
        return None;
    }
    i += first;
    match bytes.get(i) {
        Some(b'}') => Some(i),
        Some(b',') => {
            i += 1;
            i += digits(i);
            (bytes.get(i) == Some(&b'}')).then_some(i)
        }
        _ => None,
    }
}

/// 원본 `sanitize_braces`: 반복 수량자가 아닌 `{`·`}`를 글자로 바꾼다. `\p{…}`·`\P{…}`·`\x{…}`·`\u{…}`는 그대로 둔다.
fn sanitize_braces(pattern: &str) -> String {
    if !pattern.contains(['{', '}']) {
        return pattern.to_string();
    }
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0;
    while let Some(ch) = pattern.get(i..).and_then(|rest| rest.chars().next()) {
        if ch == '\\'
            && let Some(escaped) = pattern.get(i + 1..).and_then(|rest| rest.chars().next())
        {
            out.push('\\');
            out.push(escaped);
            i += 1 + escaped.len_utf8();
            if matches!(escaped, 'p' | 'P' | 'x' | 'u') && bytes.get(i) == Some(&b'{') {
                let end = bytes.get(i..).and_then(|rest| rest.iter().position(|b| *b == b'}')).map_or(pattern.len(), |p| i + p + 1);
                out.push_str(pattern.get(i..end).unwrap_or(""));
                i = end;
            }
            continue;
        }
        if ch == '{' {
            if let Some(end) = find_valid_repetition(bytes, i) {
                out.push_str(pattern.get(i..=end).unwrap_or(""));
                i = end + 1;
            } else {
                out.push_str("\\{");
                i += 1;
            }
            continue;
        }
        if ch == '}' {
            out.push_str("\\}");
            i += 1;
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 원본 `escape_unescaped_parentheses`: 이스케이프되지 않은 괄호를 글자로 바꾼다.
fn escape_unescaped_parentheses(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            out.push(ch);
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if matches!(ch, '(' | ')') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 컴파일된 패턴. 원본 `CompiledMatcher`(`grep.rs`)의 `Rust`/`Pcre`에 대응한다.
enum Matcher {
    Fast(Regex),
    /// `regex`가 거절한 패턴(둘러보기·역참조 등)용 역추적 엔진.
    Backtrack(Box<fancy_regex::Regex>),
}

impl Matcher {
    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Fast(re) => re.is_match(line),
            // 역추적 한도 초과는 일치 없음으로 친다(모듈 문서 "원본과 다른 점").
            Self::Backtrack(re) => re.is_match(line).unwrap_or(false),
        }
    }

    /// 겹치지 않는 일치마다 `(시작, 끝)` 바이트 위치로 `visit`을 부른다. `visit`이 거짓을 돌려주면 멈춘다.
    fn each_match(&self, text: &str, mut visit: impl FnMut(usize, usize) -> bool) {
        match self {
            Self::Fast(re) => {
                for m in re.find_iter(text) {
                    if !visit(m.start(), m.end()) {
                        return;
                    }
                }
            }
            Self::Backtrack(re) => {
                for m in re.find_iter(text) {
                    let Ok(m) = m else { return };
                    if !visit(m.start(), m.end()) {
                        return;
                    }
                }
            }
        }
    }
}

/// 원본 `build_matcher`(`grep.rs:1035`). 틀린 정규식은 오류로 돌려주지 않고 글자 그대로 찾기로 넘어간다.
fn build_matcher(pattern: &str, ignore_case: bool) -> Result<Matcher, ToolError> {
    let fast = |source: &str| RegexBuilder::new(source).case_insensitive(ignore_case).multi_line(true).build();
    let backtrack = |source: &str| fancy_regex::RegexBuilder::new(source).case_insensitive(ignore_case).multi_line(true).build();
    let sanitized = sanitize_braces(pattern);
    let error = match fast(&sanitized) {
        Ok(re) => return Ok(Matcher::Fast(re)),
        Err(error) => error.to_string(),
    };
    if let Ok(re) = backtrack(&sanitized) {
        return Ok(Matcher::Backtrack(Box::new(re)));
    }
    if error.contains("unclosed group") || error.contains("unopened group") {
        let escaped = escape_unescaped_parentheses(&sanitized);
        if escaped != sanitized {
            if let Ok(re) = fast(&escaped) {
                return Ok(Matcher::Fast(re));
            }
            if let Ok(re) = backtrack(&escaped) {
                return Ok(Matcher::Backtrack(Box::new(re)));
            }
        }
    }
    fast(&regex::escape(pattern)).map(Matcher::Fast).map_err(|_| ToolError::new(format!("Regex error: {error}")))
}

/// 원본 `bytes_to_trimmed_string` + `truncate_line`: 끝 공백을 지우고, 상한을 넘으면 `상한 - 3`바이트(글자 경계)에서 자르고 `...`을 붙인다.
fn shown_line(raw: &str) -> (String, bool) {
    let line = raw.trim_end();
    if line.len() <= MAX_COLUMN {
        return (line.to_string(), false);
    }
    let mut cut = MAX_COLUMN - 3;
    while cut > 0 && !line.is_char_boundary(cut) {
        cut -= 1;
    }
    (format!("{}...", line.get(..cut).unwrap_or("")), true)
}

enum FileSearchStop {
    Cancelled,
    TimedOut,
}

fn search_file(
    path: &Path,
    re: &Matcher,
    literal: Option<&[u8]>,
    multiline: bool,
    cap: usize,
    deadline: Option<Instant>,
    cancel: Option<&gjc_core::Cancel>,
) -> Result<Option<FileHits>, FileSearchStop> {
    let check_stop = |n: usize| -> Result<(), FileSearchStop> {
        if n == 0 || n.is_multiple_of(256) {
            if cancel.is_some_and(gjc_core::Cancel::is_cancelled) {
                return Err(FileSearchStop::Cancelled);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(FileSearchStop::TimedOut);
            }
        }
        Ok(())
    };
    check_stop(0)?;
    let Ok(meta) = std::fs::metadata(path) else { return Ok(None) };
    if meta.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let Ok(data) = std::fs::read(path) else { return Ok(None) };
    if data.get(..BINARY_SNIFF_BYTES.min(data.len())).is_none_or(|head| head.contains(&0)) {
        return Ok(None);
    }
    if let Some(lit) = literal
        && gjc_hot::find(&data, lit).is_none()
    {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&data);
    let bytes = text.as_bytes();
    let idx = LineIndex::new(bytes);
    let count = idx.count();
    // 일치 항목: `(첫 줄, 끝 줄)`(0부터). 한 줄 패턴이면 둘이 같다.
    let mut found = Blocks::new(cap, multiline);
    let last_line = count.saturating_sub(1);
    let mut stop_reason: Option<FileSearchStop> = None;

    if multiline {
        let mut iter_count = 0usize;
        re.each_match(&text, |start, end| {
            iter_count += 1;
            if let Err(reason) = check_stop(iter_count) {
                stop_reason = Some(reason);
                return false;
            }
            let first = idx.line_of(start).min(last_line);
            let last = idx.line_of(if end > start { end - 1 } else { start }).min(last_line);
            found.push(first, last)
        });
    } else if let Some(lit) = literal {
        let mut off = 0usize;
        let mut iter_count = 0usize;
        while let Some(p) = bytes.get(off..).and_then(|s| gjc_hot::find(s, lit)) {
            iter_count += 1;
            check_stop(iter_count)?;
            let abs = off + p;
            let li = idx.line_of(abs);
            if !found.push(li, li) {
                break;
            }
            off = idx.start(li + 1).max(abs + 1);
        }
    } else {
        for i in 0..count {
            check_stop(i + 1)?;
            let line = text.get(idx.start(i)..idx.end(i)).unwrap_or("");
            let line = line.strip_suffix('\r').unwrap_or(line);
            if re.is_match(line) && !found.push(i, i) {
                break;
            }
        }
    }
    if let Some(reason) = stop_reason {
        return Err(reason);
    }
    let total = found.total();
    let capped = found.extra > 0;
    let Blocks { kept: blocks, next_excluded, .. } = found;
    if blocks.is_empty() {
        return Ok(None);
    }

    let context_row = |l: usize| {
        let (shown, _) = shown_line(text.get(idx.start(l)..idx.end(l)).unwrap_or(""));
        (l + 1, shown, false)
    };
    let mut line_truncated = false;
    let mut rows: Vec<(usize, String, bool)> = Vec::new();
    // 이미 낸 줄의 다음 줄(0부터).
    let mut next_free = 0usize;
    for (k, &(first, last)) in blocks.iter().enumerate() {
        for l in first.saturating_sub(CONTEXT_BEFORE).max(next_free)..first {
            rows.push(context_row(l));
        }
        let (shown, truncated) = shown_line(text.get(idx.start(first)..idx.end(last)).unwrap_or(""));
        line_truncated |= truncated;
        rows.push((first + 1, shown, true));
        let bound = blocks.get(k + 1).map(|b| b.0).or(next_excluded).unwrap_or(count).min(count);
        let after_end = (last + 1 + CONTEXT_AFTER).min(bound).max(last + 1);
        for l in last + 1..after_end {
            rows.push(context_row(l));
        }
        next_free = after_end;
    }
    Ok(Some(FileHits { rows, match_count: blocks.len(), capped, line_truncated, total }))
}

struct Scope {
    files: Vec<PathBuf>,
    /// `files`와 나란한 찾기 대상(있는 경로 인자) 번호. 전체 일치 상한은 대상마다 따로 센다.
    targets: Vec<usize>,
    missing: Vec<String>,
    single_file: bool,
    timed_out: bool,
    /// 원본 `scopePath`: 찾은 범위의 표시 경로.
    scope_path: String,
    /// 원본 `searchPath`: 찾기를 시작한 절대 경로(여러 경로면 공통 밑 경로).
    search_path: String,
}

/// 원본 `resolveToCwd`: 절대 경로는 그대로, 상대 경로는 cwd에 붙여 정리한다. `/`만 있으면 cwd다.
pub(crate) fn resolve_to_cwd(cwd: &Path, base: &str) -> PathBuf {
    let expanded = expand_path(base);
    if !expanded.is_empty() && expanded.bytes().all(|b| b == b'/') {
        return cwd.to_path_buf();
    }
    if Path::new(&expanded).is_absolute() { PathBuf::from(expanded) } else { lexical_normalize(&cwd.join(expanded)) }
}

/// 원본 `findCommonBasePath`: 경로들이 함께 가진 앞쪽 구성 요소.
pub(crate) fn common_base_path(paths: &[PathBuf]) -> PathBuf {
    let mut iter = paths.iter().map(|p| lexical_normalize(p));
    let Some(first) = iter.next() else { return PathBuf::from(".") };
    let mut common: Vec<std::ffi::OsString> = first.components().map(|c| c.as_os_str().to_os_string()).collect();
    for candidate in iter {
        let shared = common.iter().zip(candidate.components()).take_while(|(a, b)| a.as_os_str() == b.as_os_str()).count();
        common.truncate(shared);
    }
    if common.is_empty() { PathBuf::from("/") } else { common.iter().collect() }
}

fn collect_scope(p: &Params, ctx: &ToolContext, deadline: Instant) -> Result<Scope, ToolError> {
    let mut scope = Scope { files: Vec::new(), targets: Vec::new(), missing: Vec::new(), single_file: false, timed_out: false, scope_path: String::new(), search_path: String::new() };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    // 있는 경로만: `(원문, 밑 경로, 파일 하나를 가리키는가)`.
    let mut valid: Vec<(String, String, bool)> = Vec::new();
    for raw in &p.paths {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::new("Operation aborted"));
        }
        // 원본 #7892/#7987: 대상마다 남은 시간으로 새 마감 시각을 계산해 다중 경로에서 걸리거나
        // 만료된 시간 초과가 잘못 분류되지 않게 한다.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            scope.timed_out = true;
            break;
        }
        let target_deadline = Instant::now() + remaining;
        let (base, glob) = parse_find_pattern(raw);
        let base_abs = resolve_path(&ctx.cwd, &base);
        let Ok(meta) = std::fs::metadata(&base_abs) else {
            scope.missing.push(raw.clone());
            continue;
        };
        let matcher = match glob.as_deref() {
            Some(g) => Some(compile_glob(g).map_err(ToolError::new)?),
            None => None,
        };
        if !meta.is_dir() && matcher.is_some() {
            return Err(ToolError::new(format!("Path is not a directory: {}", base_abs.display())));
        }
        valid.push((raw.clone(), base.clone(), !meta.is_dir() && matcher.is_none()));
        let walked = collect_files(&base_abs, matcher.as_ref(), WalkOpts { hidden: true, gitignore: p.gitignore, node_modules: false, want_mtime: false }, target_deadline, &ctx.cancel, None);
        if walked.cancelled {
            return Err(ToolError::new("Operation aborted"));
        }
        let target = valid.len() - 1;
        for (f, _) in walked.files {
            if seen.insert(f.clone()) {
                scope.files.push(f);
                scope.targets.push(target);
            }
        }
        if walked.timed_out {
            scope.timed_out = true;
            break;
        }
    }
    if !scope.timed_out && scope.files.is_empty() && scope.missing.len() == p.paths.len() {
        return Err(ToolError::new(format!("Path not found: {}", scope.missing.join(", "))));
    }
    // 원본 `resolveSearchPathItems`: 경로 인자가 여럿일 때 모두 파일이면(`exactFilePaths`) 파일마다, 공통 밑 경로가
    // 파일 시스템 뿌리면(`targets`) 인자마다 네이티브 grep을 따로 부른다. 그 밖에는 한 번에 찾으므로 전체 상한도 하나다.
    let per_item = valid.len() > 1
        && (valid.iter().all(|v| v.2) || common_base_path(&valid.iter().map(|v| resolve_to_cwd(&ctx.cwd, &v.1)).collect::<Vec<_>>()).parent().is_none());
    if !per_item {
        scope.targets.iter_mut().for_each(|t| *t = 0);
    }
    let mut paired: Vec<(PathBuf, usize)> = std::mem::take(&mut scope.files).into_iter().zip(std::mem::take(&mut scope.targets)).collect();
    paired.sort();
    (scope.files, scope.targets) = paired.into_iter().unzip();
    // 원본 `resolveToolSearchScope`(`tools/path-utils.ts:795-818`): 없는 경로를 뺀 뒤 하나만 남으면 그 경로가 범위다.
    // 파일 하나면 묶음 머리 없이 내고 파일별 한도는 200이다(`isMultiScope`가 거짓).
    if let [(_, base, is_file)] = valid.as_slice() {
        let search_path = resolve_to_cwd(&ctx.cwd, base);
        scope.single_file = *is_file;
        scope.scope_path = format_path_relative_to_cwd(&ctx.cwd, &search_path.to_string_lossy(), false);
        scope.search_path = search_path.to_string_lossy().into_owned();
    } else {
        let mut unique: Vec<String> = Vec::new();
        let mut bases: Vec<PathBuf> = Vec::new();
        for (raw, base, _) in &valid {
            if !unique.contains(raw) {
                unique.push(raw.clone());
                bases.push(resolve_to_cwd(&ctx.cwd, base));
            }
        }
        scope.scope_path = scope_display(&ctx.cwd, &unique);
        scope.search_path = common_base_path(&bases).to_string_lossy().into_owned();
    }
    Ok(scope)
}

struct Outcome {
    scope: Scope,
    hits: Vec<Option<FileHits>>,
    /// 원본 네이티브 grep의 `limitReached`: 어느 찾기 대상의 일치가 `INTERNAL_TOTAL_CAP`에 닿았다.
    limit_reached: bool,
}

fn run_search(p: &Params, ctx: &ToolContext, deadline: Instant) -> Result<Outcome, ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::new("Operation aborted"));
    }
    let multiline = p.pattern.contains('\n') || p.pattern.contains("\\n");
    let re = build_matcher(&p.pattern, p.ignore_case)?;
    let mut scope = collect_scope(p, ctx, deadline)?;
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::new("Operation aborted"));
    }
    if scope.timed_out || Instant::now() >= deadline {
        scope.timed_out = true;
        return Ok(Outcome { scope, hits: Vec::new(), limit_reached: false });
    }
    let literal: Option<&[u8]> = (!p.ignore_case && !multiline && is_literal(&p.pattern)).then_some(p.pattern.as_bytes());
    let cap = if scope.single_file { SINGLE_FILE_MATCHES } else { MULTI_FILE_PER_FILE_MATCHES };

    let n = scope.files.len();
    let workers = std::thread::available_parallelism().map_or(2, |x| x.get()).min(8).min(n.max(1));
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let timed_out = AtomicBool::new(scope.timed_out);
    let files = &scope.files;

    let mut hits: Vec<Option<FileHits>> = Vec::with_capacity(n);
    hits.resize_with(n, || None);
    let mut panicked = false;
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut local: Vec<(usize, FileHits)> = Vec::new();
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = files.get(i) else { break };
                        if ctx.cancel.is_cancelled() {
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        if Instant::now() >= deadline {
                            timed_out.store(true, Ordering::Relaxed);
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        match search_file(path, &re, literal, multiline, cap, Some(deadline), Some(&ctx.cancel)) {
                            Ok(Some(h)) => local.push((i, h)),
                            Ok(None) => {}
                            Err(FileSearchStop::Cancelled) => {
                                stop.store(true, Ordering::Relaxed);
                                break;
                            }
                            Err(FileSearchStop::TimedOut) => {
                                timed_out.store(true, Ordering::Relaxed);
                                stop.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    local
                })
            })
            .collect();
        for h in handles {
            match h.join() {
                Ok(local) => {
                    for (i, fh) in local {
                        if let Some(slot) = hits.get_mut(i) {
                            *slot = Some(fh);
                        }
                    }
                }
                Err(_) => panicked = true,
            }
        }
    });
    if panicked {
        return Err(ToolError::new("Search worker panicked"));
    }
    if ctx.cancel.is_cancelled() {
        return Err(ToolError::new("Operation aborted"));
    }
    scope.timed_out = timed_out.load(Ordering::Relaxed);
    if scope.timed_out {
        return Ok(Outcome { scope, hits: Vec::new(), limit_reached: false });
    }
    // 원본 `aggregate_parallel_results`: 대상마다 파일 순서대로 일치를 상한까지만 내고, 상한에 닿은 뒤의 파일은 버린다.
    // 상한이 파일 중간에 걸리면 그 파일은 남은 수만큼만 다시 모은다(뒤 문맥은 버린 일치 앞에서 멈춘다).
    let mut emitted: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let mut limit_reached = false;
    for (i, slot) in hits.iter_mut().enumerate() {
        let Some(h) = slot.as_ref() else { continue };
        let used = emitted.entry(scope.targets.get(i).copied().unwrap_or(0)).or_insert(0);
        let left = INTERNAL_TOTAL_CAP - *used;
        if left == 0 {
            *slot = None;
            continue;
        }
        let keep = h.total.min(left);
        *used += keep;
        if keep < h.match_count {
            // 남은 수가 파일별 한도보다 작으므로 원본의 파일별 넘침(`list.length > perFileMatchCap`)은 아니다.
            *slot = match search_file(&scope.files[i], &re, literal, multiline, keep, Some(deadline), Some(&ctx.cancel)) {
                Ok(hit) => hit.map(|mut h| {
                    h.capped = false;
                    h
                }),
                Err(FileSearchStop::Cancelled) => return Err(ToolError::new("Operation aborted")),
                Err(FileSearchStop::TimedOut) => {
                    scope.timed_out = true;
                    return Ok(Outcome { scope, hits: Vec::new(), limit_reached: false });
                }
            };
        }
        limit_reached |= *used >= INTERNAL_TOTAL_CAP;
    }
    Ok(Outcome { scope, hits, limit_reached })
}

/// 원본 `formatCodeFrameLine`(`tools/render-utils.ts:192`): 화면용 줄. 일치 줄은 번호 앞에 `*`가 붙는다.
fn code_frame_line(is_match: bool, line_number: usize, content: &str, width: usize) -> String {
    let gutter = if is_match { format!("*{line_number}") } else { line_number.to_string() };
    format!("{gutter:>pad$}│{content}", pad = width + 1)
}

async fn execute_search(args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    let params = parse_params(&args)?;
    let (timeout, deadline) = clamp_timeout(params.timeout);
    let cwd = ctx.cwd.clone();
    let skip = params.skip;
    let out = {
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || run_search(&params, &ctx, deadline))
    }
    .await
    .map_err(join_err)??;
    if out.scope.timed_out {
        return Err(ToolError::new(format!("Search timed out after {}s; increase timeout or narrow paths/pattern", seconds_text(timeout))));
    }

    let Outcome { scope, hits, limit_reached } = out;
    let mut with_matches: Vec<(&PathBuf, &FileHits)> = Vec::new();
    for (f, h) in scope.files.iter().zip(hits.iter()) {
        if let Some(h) = h {
            with_matches.push((f, h));
        }
    }
    let per_file_limit_reached = with_matches.iter().any(|(_, h)| h.capped);
    let total_files = with_matches.len();
    let can_paginate = !scope.single_file;
    let skip_files = if can_paginate { skip.min(total_files) } else { 0 };
    let window_end = if can_paginate { (skip_files + DEFAULT_FILE_LIMIT).min(total_files) } else { total_files };
    let file_limit_reached = can_paginate && total_files > skip_files + DEFAULT_FILE_LIMIT;
    let window = with_matches.get(skip_files..window_end).unwrap_or_default();
    let missing_note = (!scope.missing.is_empty()).then(|| format!("Skipped missing paths: {}", scope.missing.join(", ")));

    // `details`의 키 순서는 원본(`tools/search.ts:546,658`)을 따른다.
    let mut details = Map::new();
    details.insert("scopePath".into(), json!(scope.scope_path));
    details.insert("searchPath".into(), json!(scope.search_path));

    if window.is_empty() {
        let mut text = "No matches found".to_string();
        if let Some(n) = &missing_note {
            text.push('\n');
            text.push_str(n);
        }
        details.insert("matchCount".into(), json!(0));
        details.insert("fileCount".into(), json!(0));
        details.insert("files".into(), json!([]));
        details.insert("truncated".into(), json!(false));
        if !scope.missing.is_empty() {
            details.insert("missingPaths".into(), json!(scope.missing));
        }
        return Ok(ResultBuilder::new(details).text(wrap_untrusted_content(&text)).done());
    }

    // 파일마다 모델용 줄과 화면용 줄을 만든다(원본 `renderMatchesForFile`).
    struct Rendered {
        rel: String,
        model: Vec<String>,
        display: Vec<String>,
    }
    let mut line_truncated = false;
    let mut match_total = 0usize;
    let mut rendered: Vec<Rendered> = Vec::with_capacity(window.len());
    let mut file_matches: Vec<Value> = Vec::with_capacity(window.len());
    for (path, h) in window {
        let rel = display_path(&cwd, path);
        let width = h.rows.iter().map(|(n, _, _)| n.to_string().len()).max().unwrap_or(0);
        let mut model = Vec::with_capacity(h.rows.len() + 2);
        let mut display = Vec::with_capacity(h.rows.len() + 2);
        let mut last: Option<usize> = None;
        for (n, line, is_match) in &h.rows {
            if last.is_some_and(|l| *n > l + 1) {
                model.push("...".to_string());
                display.push(format!("{}│...", " ".repeat(width + 1)));
            }
            // 원본 `formatMatchLine`: 줄 번호 접두(`*5|…`/` 9|…`).
            model.push(format_match_line(*n, line, *is_match));
            display.push(code_frame_line(*is_match, *n, line, width));
            last = Some(*n);
        }
        line_truncated |= h.line_truncated;
        match_total += h.match_count;
        file_matches.push(json!({"path": rel, "count": h.match_count}));
        rendered.push(Rendered { rel, model, display });
    }
    let files: Vec<&str> = rendered.iter().map(|r| r.rel.as_str()).collect();

    let mut out_lines: Vec<String> = Vec::new();
    let mut display_lines: Vec<String> = Vec::new();
    if scope.single_file {
        for r in &rendered {
            out_lines.extend(r.model.iter().cloned());
            display_lines.extend(r.display.iter().cloned());
        }
    } else {
        // 원본 `formatGroupedFiles`: 디렉터리별로 묶는다(첫 등장 순서). 루트 파일은 `# name` 한 줄 머리.
        let mut dirs: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, r) in rendered.iter().enumerate() {
            let dir = match Path::new(&r.rel).parent().map(|p| p.to_string_lossy().replace('\\', "/")) {
                Some(d) if !d.is_empty() => d,
                _ => ".".to_string(),
            };
            match dirs.iter_mut().find(|(d, _)| *d == dir) {
                Some((_, v)) => v.push(i),
                None => dirs.push((dir, vec![i])),
            }
        }
        let base_name = |rel: &str| Path::new(rel).file_name().map_or_else(|| rel.to_string(), |n| n.to_string_lossy().into_owned());
        for (dir, members) in &dirs {
            if dir == "." {
                for &i in members {
                    let Some(r) = rendered.get(i) else { continue };
                    if !out_lines.is_empty() {
                        out_lines.push(String::new());
                        display_lines.push(String::new());
                    }
                    let header = format!("# {}", base_name(&r.rel));
                    out_lines.push(header.clone());
                    display_lines.push(header);
                    out_lines.extend(r.model.iter().cloned());
                    display_lines.extend(r.display.iter().cloned());
                }
                continue;
            }
            if !out_lines.is_empty() {
                out_lines.push(String::new());
                display_lines.push(String::new());
            }
            let dir_header = format!("# {dir}/");
            out_lines.push(dir_header.clone());
            display_lines.push(dir_header);
            for &i in members {
                let Some(r) = rendered.get(i) else { continue };
                let file_header = format!("## {}", base_name(&r.rel));
                out_lines.push(file_header.clone());
                display_lines.push(file_header);
                out_lines.extend(r.model.iter().cloned());
                display_lines.extend(r.display.iter().cloned());
            }
        }
    }
    if file_limit_reached {
        out_lines.push(String::new());
        out_lines.push(format!("Showing files {}-{window_end} of {total_files}. Use skip={window_end} for the next page, or narrow paths/pattern.", skip_files + 1));
    }
    if let Some(n) = &missing_note {
        out_lines.push(String::new());
        out_lines.push(n.clone());
    }
    let raw = out_lines.join("\n");
    let truncation = truncate_head(&raw, usize::MAX, DEFAULT_MAX_BYTES);

    details.insert("matchCount".into(), json!(match_total));
    details.insert("fileCount".into(), json!(files.len()));
    details.insert("files".into(), json!(files));
    details.insert("fileMatches".into(), json!(file_matches));
    details.insert("truncated".into(), json!(file_limit_reached || per_file_limit_reached || limit_reached || truncation.is_truncated() || line_truncated));
    if file_limit_reached {
        details.insert("fileLimitReached".into(), json!(DEFAULT_FILE_LIMIT));
    }
    if per_file_limit_reached {
        details.insert("perFileLimitReached".into(), json!(if scope.single_file { SINGLE_FILE_MATCHES } else { MULTI_FILE_PER_FILE_MATCHES }));
    }
    details.insert("displayContent".into(), json!(display_lines.join("\n")));
    if !scope.missing.is_empty() {
        details.insert("missingPaths".into(), json!(scope.missing));
    }
    if truncation.is_truncated() {
        details.insert("truncation".into(), truncation.to_json());
    }
    if line_truncated {
        details.insert("linesTruncated".into(), json!(true));
    }
    // 줄 상한·절단 안내는 마무리 단계가 메타에서 만들어 닫는 울타리 뒤에 붙인다(원본 `.limits({ columnMax })`·`.truncation(…)`).
    let mut builder = ResultBuilder::new(details).text(wrap_untrusted_content(&truncation.content));
    if line_truncated {
        builder = builder.column_truncated(MAX_COLUMN);
    }
    Ok(builder.truncation(&truncation, Direction::Head, &TruncationOptions::default()).done())
}

impl AgentTool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        static CACHE: crate::edit_mode::DescriptionCache = [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
        crate::edit_mode::display_description(&CACHE, DESCRIPTION, "- Text output is anchor-prefixed", "- Text output is line-number-prefixed", self.display_mode())
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"_i": {"type": "string"}, "pattern": {"type": "string", "description": "regex pattern"}, "paths": {"description": "files, directories, globs, or internal URLs to search (defaults to the working directory when omitted)", "minItems": 1, "type": "array", "items": {"type": "string", "description": "file, directory, glob, or internal URL to search"}}, "i": {"description": "case-insensitive search", "type": "boolean"}, "gitignore": {"description": "respect gitignore", "type": "boolean"}, "skip": {"description": "files to skip before collecting results — use to paginate when the prior call hit the file limit", "type": "number"}, "timeout": {"default": 5, "description": "timeout in seconds (0.5–60)", "type": "number", "minimum": 0.5, "maximum": 60}}, "required": ["pattern"], "additionalProperties": false})
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(execute_search(args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 결과는 항상 `<untrusted-content>`로 감싸인다(원본 실측). 감싸임을 확인하고 안쪽 본문을 돌려준다.
    fn unwrapped(r: &ToolResult) -> String {
        let t = r.joined_text();
        let inner = t.strip_prefix("<untrusted-content>\n").and_then(|t| t.strip_suffix("\n</untrusted-content>"));
        assert!(inner.is_some(), "검색 결과가 untrusted-content로 감싸이지 않았다: {t}");
        inner.unwrap_or_default().to_string()
    }

    async fn search(d: &Path, args: Value) -> Result<ToolResult, ToolError> {
        SearchTool::default().execute("t", args, ToolContext::new(d)).await
    }

    /// 줄 번호 접두 한 줄.
    fn m(n: usize, line: &str, is_match: bool) -> String {
        format_match_line(n, line, is_match)
    }

    fn put(d: &Path, rel: &str, body: &str) {
        let p = d.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, body).unwrap();
    }

    #[tokio::test]
    async fn case_sensitive_by_default_and_ignore_case() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "Hello\nworld\n");
        let r = search(d.path(), json!({"pattern": "hello", "paths": ["a.txt"]})).await.unwrap();
        assert_eq!(unwrapped(&r), "No matches found");
        let r = search(d.path(), json!({"pattern": "hello", "paths": ["a.txt"], "i": true})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("{}\n{}", m(1, "Hello", true), m(2, "world", false)));
    }

    #[tokio::test]
    async fn multiple_files_grouped_with_context_and_gaps() {
        let d = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 1..=12 {
            body.push_str(&if i == 2 || i == 10 { format!("needle {i}\n") } else { format!("line {i}\n") });
        }
        put(d.path(), "src/a.rs", &body);
        put(d.path(), "src/b.rs", "fn needle() {}\n");
        put(d.path(), "top.rs", "needle\n");
        put(d.path(), "src/none.rs", "nothing\n");
        let r = search(d.path(), json!({"pattern": "needle"})).await.unwrap();
        let a_rows = [(1, "line 1", false), (2, "needle 2", true), (3, "line 3", false), (4, "line 4", false), (5, "line 5", false)]
            .iter()
            .map(|(n, l, hit)| m(*n, l, *hit))
            .collect::<Vec<_>>()
            .join("\n");
        let a_tail = [(9, "line 9", false), (10, "needle 10", true), (11, "line 11", false), (12, "line 12", false)].iter().map(|(n, l, hit)| m(*n, l, *hit)).collect::<Vec<_>>().join("\n");
        let expected = format!(
            "# src/\n## a.rs\n{a_rows}\n...\n{a_tail}\n## b.rs\n{}\n\n# top.rs\n{}",
            m(1, "fn needle() {}", true),
            m(1, "needle", true)
        );
        assert_eq!(unwrapped(&r), expected);
        let det = r.details.unwrap();
        assert_eq!(det["fileCount"], 3);
        assert_eq!(det["matchCount"], 4);
        assert_eq!(det["scopePath"], ".");
        assert_eq!(det["searchPath"], d.path().to_string_lossy().as_ref());
        // 화면용 글: 번호 칸은 파일마다 가장 긴 번호에 맞추고, 일치 줄은 번호 앞에 `*`, 건너뛴 곳은 빈 칸 + `│...`.
        assert_eq!(
            det["displayContent"],
            "# src/\n## a.rs\n  1│line 1\n *2│needle 2\n  3│line 3\n  4│line 4\n  5│line 5\n   │...\n  9│line 9\n*10│needle 10\n 11│line 11\n 12│line 12\n## b.rs\n*1│fn needle() {}\n\n# top.rs\n*1│needle"
        );
    }

    #[tokio::test]
    async fn gitignore_and_binary_skipped() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), ".gitignore", "ignored.txt\n");
        put(d.path(), "ignored.txt", "needle\n");
        put(d.path(), "bin.dat", "needle\0\n");
        put(d.path(), "ok.txt", "needle\n");
        let r = search(d.path(), json!({"pattern": "needle"})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("# ok.txt\n{}", m(1, "needle", true)));
        let r = search(d.path(), json!({"pattern": "needle", "gitignore": false})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("# ignored.txt\n{0}\n\n# ok.txt\n{0}", m(1, "needle", true)));
    }

    #[tokio::test]
    async fn regex_multiline_and_errors() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "m.txt", "alpha\nbeta\ngamma\n");
        // 원본 실측(`head 1\\nhead 2`): 여러 줄 일치는 첫 줄 번호의 한 항목이고, 뒤 문맥 앞에 `...`이 낀다.
        let r = search(d.path(), json!({"pattern": "alpha\\nbeta", "paths": ["m.txt"]})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("{}\n...\n{}", m(1, "alpha\nbeta", true), m(3, "gamma", false)));
        assert_eq!(r.details.as_ref().unwrap()["displayContent"], "*1│alpha\nbeta\n  │...\n 3│gamma");
        assert_eq!(r.details.as_ref().unwrap()["matchCount"], 1);
        let r = search(d.path(), json!({"pattern": "^g\\w+$", "paths": ["m.txt"]})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("{}\n{}", m(2, "beta", false), m(3, "gamma", true)));
        assert_eq!(search(d.path(), json!({"pattern": ""})).await.unwrap_err().0, "Pattern must not be empty");
        assert_eq!(search(d.path(), json!({"pattern": " \t"})).await.unwrap_err().0, "Pattern must not be empty");
        // 패턴 앞뒤 공백은 지운다(원본 실측: `line (5|9) `가 `line 50`도 찾는다).
        let r = search(d.path(), json!({"pattern": " alph ", "paths": ["m.txt"]})).await.unwrap();
        assert!(unwrapped(&r).starts_with(&m(1, "alpha", true)), "{}", unwrapped(&r));
        assert_eq!(search(d.path(), json!({"pattern": "x", "skip": -1})).await.unwrap_err().0, "Skip must be a non-negative number");
        // 틀린 정규식은 오류가 아니다. 괄호·중괄호를 글자로 보고 찾는다(원본 실측: `(unclosed` → `No matches found`).
        assert_eq!(unwrapped(&search(d.path(), json!({"pattern": "(unclosed"})).await.unwrap()), "No matches found");
        put(d.path(), "p.txt", "call(arg\n${name} x{2}\nab+c\n");
        let r = search(d.path(), json!({"pattern": "call(", "paths": ["p.txt"]})).await.unwrap();
        assert!(unwrapped(&r).starts_with(&m(1, "call(arg", true)), "{}", unwrapped(&r));
        let r = search(d.path(), json!({"pattern": "{name}", "paths": ["p.txt"]})).await.unwrap();
        assert!(unwrapped(&r).contains(&m(2, "${name} x{2}", true)), "{}", unwrapped(&r));
        let r = search(d.path(), json!({"pattern": "*+", "paths": ["p.txt"]})).await.unwrap();
        assert_eq!(unwrapped(&r), "No matches found", "두 엔진이 다 거절하면 패턴 전체를 글자로 찾는다");
        assert_eq!(search(d.path(), json!({"pattern": "x", "paths": ["missing"]})).await.unwrap_err().0, "Path not found: missing");
    }

    #[tokio::test]
    async fn per_file_cap_and_pagination() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "many.txt", &"hit\n".repeat(30));
        put(d.path(), "other.txt", "hit\n");
        let r = search(d.path(), json!({"pattern": "hit", "paths": ["many.txt", "other.txt"]})).await.unwrap();
        let det = r.details.as_ref().unwrap();
        assert_eq!(det["perFileLimitReached"], 20);
        assert_eq!(det["matchCount"], 21);
        assert_eq!(det["scopePath"], "many.txt, other.txt");
        assert_eq!(det["searchPath"], d.path().to_string_lossy().as_ref());
        // 없는 경로를 빼고 파일 하나만 남으면 한 파일 범위다: 묶음 머리가 없고 한도는 200(원본 실측).
        let r = search(d.path(), json!({"pattern": "hit", "paths": ["many.txt", "nothere.txt"]})).await.unwrap();
        let det = r.details.as_ref().unwrap();
        assert_eq!(det["matchCount"], 30);
        assert!(det.get("perFileLimitReached").is_none());
        assert_eq!(det["scopePath"], "many.txt");
        assert_eq!(det["searchPath"], d.path().join("many.txt").to_string_lossy().as_ref());
        assert_eq!(det["missingPaths"], json!(["nothere.txt"]));
        assert!(unwrapped(&r).starts_with(&m(1, "hit", true)) && unwrapped(&r).ends_with("\n\nSkipped missing paths: nothere.txt"), "{}", unwrapped(&r));
        for i in 0..25 {
            put(d.path(), &format!("f{i:02}.md"), "needle\n");
        }
        let r = search(d.path(), json!({"pattern": "needle", "paths": ["*.md"]})).await.unwrap();
        let t = unwrapped(&r);
        assert!(t.contains("Showing files 1-20 of 25. Use skip=20 for the next page, or narrow paths/pattern."), "{t}");
        let r = search(d.path(), json!({"pattern": "needle", "paths": ["*.md"], "skip": 20})).await.unwrap();
        let t = unwrapped(&r);
        assert!(t.contains("# f20.md") && t.contains("# f24.md") && !t.contains("Showing files"), "{t}");
    }

    #[tokio::test]
    async fn 전체_일치_상한은_대상마다_2000개다() {
        let d = tempfile::tempdir().unwrap();
        // a: 1990개, b: 15개(10개만 남는다), c: 버려진다.
        put(d.path(), "t/a.txt", &"hit\n".repeat(1990));
        put(d.path(), "t/b.txt", &"hit\nx\n".repeat(15));
        put(d.path(), "t/c.txt", "hit\n");
        put(d.path(), "u/z.txt", "hit\n");
        let r = search(d.path(), json!({"pattern": "hit", "paths": ["t"]})).await.unwrap();
        let det = r.details.clone().unwrap();
        assert_eq!(det["files"], json!(["t/a.txt", "t/b.txt"]), "{det}");
        assert_eq!(det["fileMatches"], json!([{"path":"t/a.txt","count":20},{"path":"t/b.txt","count":10}]));
        assert_eq!(det["truncated"], true);
        // b의 마지막 남은 일치(19행) 뒤 문맥은 버린 다음 일치(21행) 앞에서 멈춘다.
        let t = unwrapped(&r);
        assert!(t.contains(&format!("{}\n{}", m(19, "hit", true), m(20, "x", false))) && !t.contains(&m(21, "hit", true)), "{t}");
        // 공통 밑 경로로 한 번에 찾는 여러 경로는 상한을 함께 쓴다.
        let r = search(d.path(), json!({"pattern": "hit", "paths": ["t", "u"]})).await.unwrap();
        let det = r.details.clone().unwrap();
        assert_eq!(det["files"], json!(["t/a.txt", "t/b.txt"]), "{det}");
        // 모두 파일이면 파일마다 따로 찾으므로 상한도 따로다.
        let r = search(d.path(), json!({"pattern": "hit", "paths": ["t/a.txt", "t/b.txt", "u/z.txt"]})).await.unwrap();
        let det = r.details.clone().unwrap();
        assert_eq!(det["fileMatches"], json!([{"path":"t/a.txt","count":20},{"path":"t/b.txt","count":15},{"path":"u/z.txt","count":1}]), "{det}");
        // 상한에 닿지 않으면 모두 나오고 잘리지 않는다.
        put(d.path(), "v/a.txt", &"hit\n".repeat(19));
        let r = search(d.path(), json!({"pattern": "hit", "paths": ["v"]})).await.unwrap();
        assert_eq!(r.details.unwrap()["truncated"], false);
    }

    #[tokio::test]
    async fn long_lines_are_cut() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "w.txt", &format!("needle {}  \nshort  \n", "가".repeat(700)));
        let r = search(d.path(), json!({"pattern": "needle", "paths": ["w.txt"]})).await.unwrap();
        // 1021바이트 안의 글자 경계(7 + 3 × 338 = 1021)에서 자르고 `...`을 붙인다. 줄 끝 공백은 지운다.
        let cut = format!("needle {}...", "가".repeat(338));
        assert_eq!(unwrapped(&r), format!("{}\n{}", m(1, &cut, true), m(2, "short", false)));
        let det = r.details.as_ref().unwrap();
        assert_eq!(det["linesTruncated"], true);
        assert_eq!(det["truncated"], true);
        assert_eq!(det["meta"], json!({"limits": {"columnTruncated": {"maxColumn": 1024}}}));
        // 안내는 마무리 단계가 닫는 울타리 뒤에 붙인다.
        let finished = crate::meta::finish_result(r, "search", None, &crate::meta::SpillConfig::default());
        assert!(finished.joined_text().ends_with("\n</untrusted-content>\n\n[Some lines truncated to 1024 chars]"), "{}", finished.joined_text());
        // 문맥 줄만 잘렸으면 잘렸다고 적지 않는다(원본은 일치 줄의 `truncated`만 본다).
        put(d.path(), "c.txt", &format!("{}\nneedle\n", "y".repeat(3000)));
        let r = search(d.path(), json!({"pattern": "needle", "paths": ["c.txt"]})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("{}\n{}", m(1, &format!("{}...", "y".repeat(1021)), false), m(2, "needle", true)));
        assert!(r.details.as_ref().unwrap().get("linesTruncated").is_none());
    }

    #[tokio::test]
    async fn context_follows_grep_searcher_rules() {
        let d = tempfile::tempdir().unwrap();
        let body: String = (1..=300).map(|i| format!("row {i}\n")).collect();
        put(d.path(), "big.txt", &body);
        // 일치가 201개 이상이면 200개만 남기고, 마지막으로 남긴 일치의 뒤 문맥은 버린 일치 줄 앞에서 멈춘다(원본 실측: `big line 1\\d\\d\\d`).
        let r = search(d.path(), json!({"pattern": "row \\d+", "paths": ["big.txt"]})).await.unwrap();
        let t = unwrapped(&r);
        assert!(t.ends_with(&m(200, "row 200", true)), "{}", t.get(t.len().saturating_sub(120)..).unwrap_or(""));
        assert_eq!(r.details.as_ref().unwrap()["perFileLimitReached"], 200);
        assert_eq!(r.details.as_ref().unwrap()["matchCount"], 200);
        // 앞 문맥은 앞선 일치의 뒤 문맥이 낸 줄을 다시 내지 않고, 뒤 문맥은 다음 일치 앞에서 멈춘다.
        let r = search(d.path(), json!({"pattern": "row (10|12|20)$", "paths": ["big.txt"]})).await.unwrap();
        let rows = [(9, false), (10, true), (11, false), (12, true), (13, false), (14, false), (15, false)];
        let head = rows.iter().map(|(n, hit)| m(*n, &format!("row {n}"), *hit)).collect::<Vec<_>>().join("\n");
        let tail = [(19, false), (20, true), (21, false), (22, false), (23, false)].iter().map(|(n, hit)| m(*n, &format!("row {n}"), *hit)).collect::<Vec<_>>().join("\n");
        assert_eq!(unwrapped(&r), format!("{head}\n...\n{tail}"));
    }

    #[test]
    fn brace_and_paren_sanitizing() {
        assert_eq!(sanitize_braces("a{2,3}b{4}c{5,}"), "a{2,3}b{4}c{5,}");
        assert_eq!(sanitize_braces("${platform} a{b} }"), "$\\{platform\\} a\\{b\\} \\}");
        assert_eq!(sanitize_braces(r"\p{L}\x{41}\{x\}"), r"\p{L}\x{41}\{x\}");
        assert_eq!(escape_unescaped_parentheses(r"foo\(bar\)"), r"foo\(bar\)");
        assert_eq!(escape_unescaped_parentheses("fetch()"), r"fetch\(\)");
        assert!(build_matcher("foo.*(bar", false).unwrap().is_match("foo x (bar"), "괄호만 글자로 바꾸고 나머지는 정규식으로 둔다");
        assert!(build_matcher("fo+", false).unwrap().is_match("foooo"), "맞는 정규식은 건드리지 않는다");
        // `regex`가 거절하는 둘러보기·역참조는 역추적 엔진이 받는다(원본은 PCRE2).
        let look = build_matcher("(?<!foo)bar", false).unwrap();
        assert!(matches!(look, Matcher::Backtrack(_)));
        assert!(look.is_match("xbar") && !look.is_match("foobar"));
        let back = build_matcher(r"(\w+) \1", true).unwrap();
        assert!(back.is_match("the The end") && !back.is_match("one two"));
        assert!(matches!(build_matcher("*+", false).unwrap(), Matcher::Fast(_)), "두 엔진이 다 거절하면 글자 그대로");
    }

    #[tokio::test]
    async fn lookaround_patterns_search_lines_and_spans() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "l.txt", "foobar\nxbar\nbar none\nab\nab\n");
        let r = search(d.path(), json!({"pattern": "(?<!foo)bar", "paths": ["l.txt"]})).await.unwrap();
        assert_eq!(unwrapped(&r), format!("{}\n{}\n{}\n{}\n{}", m(1, "foobar", false), m(2, "xbar", true), m(3, "bar none", true), m(4, "ab", false), m(5, "ab", false)));
        // 여러 줄 패턴도 같은 엔진으로 걸친 줄을 한 항목으로 묶는다.
        let r = search(d.path(), json!({"pattern": "(ab)\\n\\1", "paths": ["l.txt"]})).await.unwrap();
        assert_eq!(r.details.as_ref().unwrap()["matchCount"], 1);
        assert!(unwrapped(&r).ends_with(&m(4, "ab\nab", true)), "{}", unwrapped(&r));
    }

    #[tokio::test]
    async fn edit_모드와_설정이_설명을_정하고_출력은_줄번호_접두를_쓴다() {
        use crate::edit_mode::{EditModeContext, EditSettings};
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "alpha\nbeta\n");
        let ctx = EditModeContext::new(EditSettings::default(), Some("anthropic/claude-sonnet-4".into()));
        let tool = SearchTool { ctx: Some(ctx.clone()) };
        async fn run(tool: &SearchTool, dir: &Path) -> Result<ToolResult, ToolError> {
            tool.execute("t", json!({"pattern": "beta", "paths": ["a.txt"]}), ToolContext::new(dir)).await
        }
        let plain = unwrapped(&run(&tool, d.path()).await.unwrap());
        assert!(plain.contains("*2|beta"), "{plain}");
        assert!(!tool.description().contains("anchor-prefixed") && !tool.description().contains("line-number-prefixed"));
        ctx.set_model(Some("zai/glm-4.6".into()));
        let glm_out = unwrapped(&run(&tool, d.path()).await.unwrap());
        assert!(glm_out.contains("*2|beta"), "{glm_out}");
        assert!(!tool.description().contains("anchor-prefixed"));
        let ln_ctx = EditModeContext::new(EditSettings { read_line_numbers: true, ..EditSettings::default() }, None);
        let ln_tool = SearchTool { ctx: Some(ln_ctx) };
        assert!(ln_tool.description().contains("Text output is line-number-prefixed"));
    }

    #[tokio::test]
    async fn multi_path_search_and_deadline_timeout_classification() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a/one.rs", "target_alpha\n");
        put(d.path(), "b/two.rs", "target_beta\n");
        put(d.path(), "c/three.rs", "target_gamma\n");
        // 다중 경로(디렉터리·파일 혼합)는 걸리지 않고 모든 대상을 찾는다 (#7892).
        let r = search(d.path(), json!({"pattern": "target_", "paths": ["a", "b/two.rs", "c"]})).await.unwrap();
        let body = unwrapped(&r);
        assert!(body.contains("target_alpha") && body.contains("target_beta") && body.contains("target_gamma"), "{body}");

        // 만료된 마감은 사용자 취소가 아니면 시간 초과로 분류된다 (#7987).
        let params = parse_params(&json!({"pattern": "target_", "paths": ["a", "b", "c"], "timeout": 0.5})).unwrap();
        let ctx = ToolContext::new(d.path());
        let expired = Instant::now() - std::time::Duration::from_millis(1);
        let out = run_search(&params, &ctx, expired).unwrap();
        assert!(out.scope.timed_out);
        let msg = format!("Search timed out after {}s; increase timeout or narrow paths/pattern", seconds_text(0.5));
        assert_eq!(msg, "Search timed out after 0.5s; increase timeout or narrow paths/pattern");

        // 사용자 취소가 함께 걸렸으면 시간 초과가 아니라 Operation aborted여야 한다.
        let cancelled_ctx = ToolContext::new(d.path());
        cancelled_ctx.cancel.cancel();
        let err = run_search(&params, &cancelled_ctx, expired).err().expect("cancelled search must error");
        assert_eq!(err.0, "Operation aborted");
    }
}

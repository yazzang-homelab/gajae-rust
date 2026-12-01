//! 자동완성 제공자(원본 `packages/tui/src/autocomplete.ts`).
//!
//! 원본과 다른 점(의도적):
//! - 비동기 약속 대신 동기 호출이다. 편집기는 요청 시각 문서 상태 확인(`isAutocompleteOriginCurrent`)을 그대로 두되, 결과는 즉시 돌아온다.
//! - 커서 열은 UTF-8 바이트 오프셋이다(원본은 UTF-16 단위). 접두 길이·삽입 길이도 바이트로 센다.
//! - 파일 퍼지 탐색은 원본이 부르는 네이티브 `fuzzyFind`(`pi-natives/src/fd.rs`)의 Rust 이식(`fd.rs`)이다.
//! - `localeCompare`(ICU 정렬)는 ASCII 범위에서 흉내 낸다(공백<기호<숫자<로마자(대소문자 무시, 소문자 먼저)<그 밖(코드포인트순)).

mod fd;
mod pathx;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub use fd::{FuzzyFindMatch, FuzzyFindOptions, fuzzy_find};

const PATH_DELIMITERS: [u8; 5] = *b" \t\"'=";
/// 인자 자동완성 콜백: 인자 접두 → 후보 목록.
type ArgumentCompletionsFn = Box<dyn Fn(&str) -> Option<Vec<AutocompleteItem>>>;
/// 인라인 힌트 콜백: 인자 접두 → 힌트 글.
type InlineHintFn = Box<dyn Fn(&str) -> Option<String>>;
/// 디렉터리 캐시 조회 결과: (이름·디렉터리 여부·심볼릭 링크 여부 목록, 해석된 디렉터리).
type CachedDirListing = (Vec<(String, bool, bool)>, String);
const MAX_AUTOCOMPLETE_SUGGESTIONS: usize = 100;
const FILE_AUTOCOMPLETE_PLACEHOLDER: &str = "\u{FFFD}";
const DIR_CACHE_TTL_MS: u128 = 2000;

// ───────── 자바스크립트 문자열 규칙 보조 ─────────

/// 자바스크립트 `\s`·`trim()`이 쓰는 공백 집합(U+FEFF 포함, U+0085 제외).
pub fn is_js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_space)
}
pub fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_space)
}

pub(crate) const JS_SPACE_CLASS: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

fn re(pattern: String) -> Regex {
    Regex::new(&pattern).unwrap_or_else(|e| panic!("정규식 오류 {pattern}: {e}"))
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

// ───────── 퍼지 맞춤 ─────────

const HANGUL_INITIAL_COMPAT_JAMO: [char; 19] =
    ['ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ'];

fn hangul_initial_jamo(unit: u16) -> Option<u16> {
    let offset = i32::from(unit) - 0xac00;
    if !(0..11172).contains(&offset) {
        return None;
    }
    Some(HANGUL_INITIAL_COMPAT_JAMO[(offset / 588) as usize] as u32 as u16)
}

fn fuzzy_char_matches(query_char: u16, target_char: u16) -> bool {
    query_char == target_char || hangul_initial_jamo(target_char) == Some(query_char)
}

/// 질의 정규화: NFC·소문자·공백과 `/ \ . _ -` 제거(원본 `normalizeFuzzyText`).
pub fn normalize_fuzzy_text(value: &str) -> String {
    nfc(value).to_lowercase().chars().filter(|c| !is_js_space(*c) && !matches!(c, '/' | '\\' | '.' | '_' | '-')).collect()
}

/// `query`가 `target`의 부분열인가. 한글 자음 하나는 음절의 초성에도 맞는다(원본 `autocompleteFuzzyMatch`).
pub fn autocomplete_fuzzy_match(query: &str, target: &str) -> bool {
    let q = utf16(query);
    let t = utf16(target);
    if q.is_empty() {
        return true;
    }
    if q.len() > t.len() {
        return false;
    }
    let mut qi = 0;
    for &tc in &t {
        if qi >= q.len() {
            break;
        }
        if fuzzy_char_matches(q[qi], tc) {
            qi += 1;
        }
    }
    qi == q.len()
}

/// 맞춤 점수. 높을수록 좋다(원본 `autocompleteFuzzyScore`).
pub fn autocomplete_fuzzy_score(query: &str, target: &str) -> f64 {
    if query.is_empty() {
        return 1.0;
    }
    if target == query {
        return 100.0;
    }
    if target.starts_with(query) {
        return 80.0;
    }
    if target.contains(query) {
        return 60.0;
    }
    let q = utf16(query);
    let t = utf16(target);
    let mut qi = 0;
    let mut gaps = 0i64;
    let mut last: i64 = -1;
    for (ti, &tc) in t.iter().enumerate() {
        if qi >= q.len() {
            break;
        }
        if fuzzy_char_matches(q[qi], tc) {
            if last >= 0 && ti as i64 - last > 1 {
                gaps += 1;
            }
            last = ti as i64;
            qi += 1;
        }
    }
    if qi != q.len() {
        return 0.0;
    }
    (40 - gaps * 5).max(1) as f64
}

fn normalize_slash_command_text(value: &str) -> String {
    static NON_ALNUM: OnceLock<Regex> = OnceLock::new();
    static SPACES: OnceLock<Regex> = OnceLock::new();
    let non = NON_ALNUM.get_or_init(|| re("[^a-z0-9]+".into()));
    let sp = SPACES.get_or_init(|| re(format!("[{JS_SPACE_CLASS}]+")));
    let replaced = non.replace_all(&value.to_lowercase(), " ").into_owned();
    sp.replace_all(js_trim(&replaced), " ").into_owned()
}

/// 슬래시 명령 이름 맞춤 순위(0이 가장 좋음, 4는 맞지 않음).
/// 친 슬래시 이름(`/war`)이 명령 이름과 맞는가: 이름 퍼지 일치나 접두·부분 일치(`get_slash_command_match_rank` < 4).
/// 설명에만 맞은 항목은 목록에는 보이지만 Enter로 완성하지 않는다(gjcn 결정: 원본 0.20.0은 `/warnme`+Enter가 `/progress`를 실행한다).
pub fn slash_name_matches(typed: &str, name: &str) -> bool {
    let typed = typed.trim_start_matches('/');
    let name = name.trim_start_matches('/');
    (typed.is_ascii() && name.is_ascii() && get_slash_command_match_rank(&typed.to_lowercase(), &name.to_lowercase()) < 4) || autocomplete_fuzzy_match(&normalize_fuzzy_text(typed), &normalize_fuzzy_text(name))
}

pub fn get_slash_command_match_rank(query: &str, command_name: &str) -> u32 {
    let normalized_query = normalize_slash_command_text(query);
    if normalized_query.is_empty() {
        return 4;
    }
    let normalized_name = normalize_slash_command_text(command_name);
    if command_name.to_lowercase().starts_with(&query.to_lowercase()) || normalized_name.starts_with(&normalized_query) {
        return 0;
    }
    let query_tokens: Vec<&str> = normalized_query.split(' ').filter(|s| !s.is_empty()).collect();
    let name_tokens: Vec<&str> = normalized_name.split(' ').filter(|s| !s.is_empty()).collect();
    if query_tokens.len() == 1 && name_tokens.contains(&query_tokens[0]) {
        return 1;
    }
    if query_tokens.len() > 1 && query_tokens.iter().enumerate().all(|(i, t)| name_tokens.get(i).is_some_and(|n| n.starts_with(t))) {
        return 2;
    }
    if query_tokens.len() == 1 && name_tokens.iter().any(|t| t.starts_with(query_tokens[0]) || t.contains(query_tokens[0])) {
        return 3;
    }
    4
}

// ───────── 인라인 코드·슬래시 토큰 ─────────

fn find_open_inline_code_span_start(text: &str) -> Option<usize> {
    let b = text.as_bytes();
    let mut open: Option<usize> = None;
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'`' {
            i += 1;
            continue;
        }
        let mut run_end = i + 1;
        while run_end < b.len() && b[run_end] == b'`' {
            run_end += 1;
        }
        if run_end - i != 1 {
            i = run_end;
            continue;
        }
        let backslashes = b[..i].iter().rev().take_while(|c| **c == b'\\').count();
        if backslashes % 2 == 0 {
            open = if open.is_none() { Some(i) } else { None };
        }
        i = run_end;
    }
    open
}

pub fn is_inside_inline_code_span(text: &str) -> bool {
    find_open_inline_code_span_start(text).is_some()
}

pub fn has_inline_code_delimiter(text: &str) -> bool {
    text.contains('`')
}

pub fn is_skill_slash_command_token(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.starts_with("/skill:") || lower.starts_with("/skill-")
}

pub fn extract_slash_command_token_prefix(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let r = RE.get_or_init(|| re(format!(r"(?:^|[{JS_SPACE_CLASS}])(/[^{JS_SPACE_CLASS}]*)$")));
    let token = r.captures(text)?.get(1)?.as_str();
    if token[1..].contains('/') || has_inline_code_delimiter(token) {
        return None;
    }
    let token_start = text.len() - token.len();
    if is_inside_inline_code_span(&text[..token_start]) {
        return None;
    }
    (token_start == 0 || is_skill_slash_command_token(token)).then(|| token.to_string())
}

pub fn is_slash_command_prompt_start(lines: &[String], cursor_line: usize, text_before_cursor: &str) -> bool {
    lines.iter().take(cursor_line).all(|l| js_trim(l).is_empty()) && js_trim_start(text_before_cursor).starts_with('/')
}

// ───────── 자료형 ─────────

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutocompleteItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    /// 이 항목을 고르면 커서 뒤에 흐리게 보일 힌트.
    pub hint: Option<String>,
}

impl AutocompleteItem {
    pub fn new(value: &str, label: &str) -> Self {
        Self { value: value.into(), label: label.into(), ..Self::default() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    SlashCommand,
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutocompleteSuggestions {
    pub items: Vec<AutocompleteItem>,
    pub prefix: String,
    pub kind: Option<SuggestionKind>,
}

pub struct SlashCommand {
    pub name: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    /// 클수록 퍼지 점수 순서보다 앞선다.
    pub priority: Option<f64>,
    pub get_argument_completions: Option<ArgumentCompletionsFn>,
    pub get_inline_hint: Option<InlineHintFn>,
}

impl SlashCommand {
    pub fn new(name: &str) -> Self {
        Self { name: name.into(), description: None, argument_hint: None, priority: None, get_argument_completions: None, get_inline_hint: None }
    }
}

/// 원본의 `SlashCommand | AutocompleteItem`.
pub enum CommandEntry {
    Slash(SlashCommand),
    Item(AutocompleteItem),
}

impl CommandEntry {
    fn name(&self) -> &str {
        match self {
            Self::Slash(c) => &c.name,
            Self::Item(i) => &i.value,
        }
    }
    fn description(&self) -> Option<&str> {
        match self {
            Self::Slash(c) => c.description.as_deref(),
            Self::Item(i) => i.description.as_deref(),
        }
    }
}

pub struct CompletionResult {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub on_applied: Option<Box<dyn FnOnce()>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForceSuggestions {
    pub items: Vec<AutocompleteItem>,
    pub prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncSlashCompletion {
    pub items: Vec<AutocompleteItem>,
    pub prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineReplace {
    /// 커서 바로 앞에서 지울 바이트 수.
    pub replace_len: usize,
    pub insert: String,
}

/// 자동완성 제공자 계약(원본 `AutocompleteProvider`).
pub trait AutocompleteProvider {
    fn get_suggestions(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<AutocompleteSuggestions>;
    fn apply_completion(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize, item: &AutocompleteItem, prefix: &str) -> CompletionResult;
    fn get_inline_hint(&mut self, _lines: &[String], _cursor_line: usize, _cursor_col: usize) -> Option<String> {
        None
    }
    fn try_sync_slash_completion(&mut self, _text_before_cursor: &str) -> Option<SyncSlashCompletion> {
        None
    }
    fn try_sync_inline_replace(&mut self, _text_before_cursor: &str) -> Option<InlineReplace> {
        None
    }
    /// 원본 `getForceFileSuggestions`(Tab 강제 파일 완성)를 지원하는가.
    fn supports_force_file_suggestions(&self) -> bool {
        false
    }
    fn get_force_file_suggestions(&mut self, _lines: &[String], _cursor_line: usize, _cursor_col: usize) -> Option<ForceSuggestions> {
        None
    }
    /// 원본 `shouldTriggerFileCompletion`이 없으면 항상 참.
    fn should_trigger_file_completion(&self, _lines: &[String], _cursor_line: usize, _cursor_col: usize) -> bool {
        true
    }
}

// ───────── 경로 접두 해석 ─────────

fn find_last_delimiter(text: &str) -> Option<usize> {
    text.bytes().rposition(|b| PATH_DELIMITERS.contains(&b))
}

fn find_unclosed_quote_start(text: &str) -> Option<usize> {
    let mut in_quotes = false;
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
            if in_quotes {
                start = i;
            }
        }
    }
    in_quotes.then_some(start)
}

fn is_token_start(text: &str, index: usize) -> bool {
    index == 0 || PATH_DELIMITERS.contains(&text.as_bytes()[index - 1])
}

fn extract_quoted_prefix(text: &str) -> Option<String> {
    let quote_start = find_unclosed_quote_start(text)?;
    if quote_start > 0 && text.as_bytes()[quote_start - 1] == b'@' {
        if !is_token_start(text, quote_start - 1) {
            return None;
        }
        return Some(text[quote_start - 1..].to_string());
    }
    if !is_token_start(text, quote_start) {
        return None;
    }
    Some(text[quote_start..].to_string())
}

struct ParsedPathPrefix<'a> {
    raw_prefix: &'a str,
    is_at_prefix: bool,
    is_quoted_prefix: bool,
}

fn parse_path_prefix(prefix: &str) -> ParsedPathPrefix<'_> {
    if let Some(r) = prefix.strip_prefix("@\"") {
        return ParsedPathPrefix { raw_prefix: r, is_at_prefix: true, is_quoted_prefix: true };
    }
    if let Some(r) = prefix.strip_prefix('"') {
        return ParsedPathPrefix { raw_prefix: r, is_at_prefix: false, is_quoted_prefix: true };
    }
    if let Some(r) = prefix.strip_prefix('@') {
        return ParsedPathPrefix { raw_prefix: r, is_at_prefix: true, is_quoted_prefix: false };
    }
    ParsedPathPrefix { raw_prefix: prefix, is_at_prefix: false, is_quoted_prefix: false }
}

fn build_completion_value(path: &str, is_directory: bool, is_at_prefix: bool, is_quoted_prefix: bool) -> String {
    let needs_quotes = is_quoted_prefix || path.contains(' ');
    let prefix = if is_at_prefix { "@" } else { "" };
    if !needs_quotes {
        return format!("{prefix}{path}");
    }
    let close = if is_directory { "" } else { "\"" };
    format!("{prefix}\"{path}{close}")
}

/// 저장소 이름 같은 믿을 수 없는 글을 한 줄 표시용으로 씻는다(원본 `sanitizeDisplayLine`).
pub fn sanitize_display_line(text: &str) -> String {
    static NEWLINES: OnceLock<Regex> = OnceLock::new();
    static ANSI: OnceLock<Regex> = OnceLock::new();
    let nl = NEWLINES.get_or_init(|| re(r"[\r\n]+".into()));
    let ansi = ANSI.get_or_init(|| re(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)".into()));
    let flat = nl.replace_all(text, " ");
    let stripped = ansi.replace_all(&flat, "");
    stripped
        .chars()
        .filter(|c| {
            let u = *c as u32;
            let control = matches!(u, 0..=8 | 0x0b..=0x1f | 0x7f..=0x9f);
            let format = matches!(u, 0x061c | 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069);
            !control && !format
        })
        .collect()
}

fn file_autocomplete_display(text: &str) -> String {
    let cleaned = sanitize_display_line(text);
    if cleaned.is_empty() { FILE_AUTOCOMPLETE_PLACEHOLDER.to_string() } else { cleaned }
}

// ───────── localeCompare 흉내 ─────────

fn primary_weight(c: char) -> (u32, u32) {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    if c.is_ascii_whitespace() {
        return (0, c as u32);
    }
    if let Some(i) = PUNCT.find(c) {
        return (1, i as u32);
    }
    if c.is_ascii_digit() {
        return (2, c as u32);
    }
    if c.is_ascii_alphabetic() {
        return (3, c.to_ascii_lowercase() as u32);
    }
    // 악센트 붙은 로마자는 밑글자와 같은 1차 가중치를 갖는다(악센트는 2차 차이).
    if let Some(base) = c.to_string().nfd().next().filter(char::is_ascii_alphabetic) {
        return (3, base.to_ascii_lowercase() as u32);
    }
    (4, c as u32)
}

/// 2차(악센트) 차이: 글자마다 NFD로 갈라 낸 결합 문자 열.
fn accent_key(s: &str) -> Vec<Vec<char>> {
    s.chars().map(|c| c.to_string().nfd().skip(1).collect()).collect()
}

fn locale_compare(a: &str, b: &str) -> Ordering {
    let primary = a.chars().map(primary_weight).cmp(b.chars().map(primary_weight));
    if primary != Ordering::Equal {
        return primary;
    }
    let secondary = accent_key(a).cmp(&accent_key(b));
    if secondary != Ordering::Equal {
        return secondary;
    }
    for (x, y) in a.chars().zip(b.chars()) {
        if x != y {
            return match (x.is_uppercase(), y.is_uppercase()) {
                (false, true) => Ordering::Less,
                (true, false) => Ordering::Greater,
                _ => x.cmp(&y),
            };
        }
    }
    Ordering::Equal
}

// ───────── 결합 제공자 ─────────

struct DirEntryInfo {
    name: String,
    is_dir: bool,
    is_symlink: bool,
}

struct DirCacheEntry {
    entries: Vec<DirEntryInfo>,
    resolved_dir: String,
    timestamp: Instant,
}

struct ScopedFuzzyQuery {
    base_dir: String,
    query: String,
    display_base: String,
}

/// 슬래시 명령과 파일 경로를 함께 다루는 제공자.
pub struct CombinedAutocompleteProvider {
    commands: Vec<CommandEntry>,
    base_path: String,
    home_dir: Option<String>,
    dir_cache: HashMap<String, DirCacheEntry>,
}

impl CombinedAutocompleteProvider {
    pub fn new(commands: Vec<CommandEntry>, base_path: &str) -> Self {
        Self { commands, base_path: base_path.to_string(), home_dir: std::env::var("HOME").ok().filter(|h| !h.is_empty()), dir_cache: HashMap::new() }
    }

    /// `~` 확장에 쓸 홈 디렉터리(기본은 `HOME`).
    pub fn set_home_dir(&mut self, home: Option<&str>) {
        self.home_dir = home.map(str::to_string);
    }

    fn homedir(&self) -> String {
        self.home_dir.clone().unwrap_or_else(|| "/".to_string())
    }

    pub fn invalidate_dir_cache(&mut self, dir: Option<&str>) {
        match dir {
            Some(d) => {
                self.dir_cache.remove(d);
            }
            None => self.dir_cache.clear(),
        }
    }
}

impl CombinedAutocompleteProvider {
    fn command_name_suggestions(&self, prefix: &str) -> Vec<AutocompleteItem> {
        let lower_prefix = prefix.to_lowercase();
        let normalized_prefix = normalize_fuzzy_text(prefix);
        if !prefix.is_empty() && normalized_prefix.is_empty() {
            return Vec::new();
        }
        let is_ascii = |name: &str| prefix.is_ascii() && name.is_ascii();
        struct Ranked {
            item: AutocompleteItem,
            score: f64,
            priority: f64,
            match_rank: u32,
            index: usize,
        }
        let mut ranked: Vec<Ranked> = Vec::new();
        let mut index = 0usize;
        for cmd in &self.commands {
            let name = cmd.name();
            if name.is_empty() {
                continue;
            }
            let lower_name = name.to_lowercase();
            let keep = autocomplete_fuzzy_match(&normalized_prefix, &normalize_fuzzy_text(name))
                || (is_ascii(name) && get_slash_command_match_rank(&lower_prefix, &lower_name) < 4)
                || cmd.description().filter(|d| !d.is_empty()).is_some_and(|d| autocomplete_fuzzy_match(&normalized_prefix, &normalize_fuzzy_text(d)));
            if !keep {
                continue;
            }
            // 원본은 거른 뒤의 위치를 index로 쓴다.
            let normalized_name = normalize_fuzzy_text(name);
            let normalized_desc = normalize_fuzzy_text(cmd.description().unwrap_or(""));
            let name_score = if autocomplete_fuzzy_match(&normalized_prefix, &normalized_name) { autocomplete_fuzzy_score(&normalized_prefix, &normalized_name) } else { 0.0 };
            let desc_score = if autocomplete_fuzzy_match(&normalized_prefix, &normalized_desc) { autocomplete_fuzzy_score(&normalized_prefix, &normalized_desc) * 0.5 } else { 0.0 };
            let (label, hint, priority) = match cmd {
                CommandEntry::Slash(c) => (c.name.clone(), c.argument_hint.clone().filter(|h| !h.is_empty()), c.priority.unwrap_or(0.0)),
                CommandEntry::Item(i) => (i.label.clone(), None, 0.0),
            };
            let desc = cmd.description().unwrap_or("").to_string();
            let full_desc = match &hint {
                Some(h) if !desc.is_empty() => format!("{h} — {desc}"),
                Some(h) => h.clone(),
                None => desc,
            };
            ranked.push(Ranked {
                item: AutocompleteItem { value: name.to_string(), label, description: (!full_desc.is_empty()).then_some(full_desc), hint: None },
                score: name_score.max(desc_score),
                priority,
                match_rank: if is_ascii(name) { get_slash_command_match_rank(&lower_prefix, &lower_name) } else { 4 },
                index,
            });
            index += 1;
        }
        ranked.sort_by(|a, b| {
            a.match_rank
                .cmp(&b.match_rank)
                .then_with(|| b.priority.partial_cmp(&a.priority).unwrap_or(Ordering::Equal))
                .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
                .then_with(|| a.index.cmp(&b.index))
        });
        ranked.into_iter().map(|r| r.item).collect()
    }

    fn extract_at_prefix(text: &str) -> Option<String> {
        if let Some(q) = extract_quoted_prefix(text)
            && q.starts_with("@\"")
        {
            return Some(q);
        }
        let token_start = find_last_delimiter(text).map_or(0, |i| i + 1);
        (text.as_bytes().get(token_start) == Some(&b'@')).then(|| text[token_start..].to_string())
    }

    fn extract_path_prefix(text: &str, force_extract: bool) -> Option<String> {
        if let Some(q) = extract_quoted_prefix(text) {
            return Some(q);
        }
        let last = find_last_delimiter(text).map_or(-1, |i| i as i64);
        let code = find_open_inline_code_span_start(text).map_or(-1, |i| i as i64);
        let prefix_start = last.max(code);
        let path_prefix = if prefix_start == -1 { text } else { &text[prefix_start as usize + 1..] };
        if force_extract {
            return Some(path_prefix.to_string());
        }
        if path_prefix.contains('/') || path_prefix.starts_with('.') || path_prefix.starts_with("~/") {
            return Some(path_prefix.to_string());
        }
        if path_prefix.is_empty() && text.ends_with(' ') {
            return Some(String::new());
        }
        None
    }

    fn expand_home_path(&self, file_path: &str) -> String {
        if let Some(rest) = file_path.strip_prefix("~/") {
            let expanded = pathx::join(&[&self.homedir(), rest]);
            if file_path.ends_with('/') && !expanded.ends_with('/') { format!("{expanded}/") } else { expanded }
        } else if file_path == "~" {
            self.homedir()
        } else {
            file_path.to_string()
        }
    }

    /// 디렉터리 경로의 각 요소를 실제 이름으로 풀어 낸다(NFC 차이는 모호하지 않을 때만 허용).
    fn resolve_directory_path(candidate: &str) -> Option<String> {
        let absolute = pathx::resolve(candidate);
        let mut resolved = "/".to_string();
        for component in pathx::components_below_root(&absolute) {
            let entries = read_dir_infos(&resolved)?;
            let exact = entries.iter().position(|e| e.name == component);
            let matching: Vec<usize> = match exact {
                Some(i) => vec![i],
                None => {
                    let c = nfc(&component);
                    entries.iter().enumerate().filter(|(_, e)| nfc(&e.name) == c).map(|(i, _)| i).collect()
                }
            };
            if matching.len() != 1 {
                return None;
            }
            let entry = &entries[matching[0]];
            let mut is_directory = entry.is_dir;
            if !is_directory && entry.is_symlink {
                is_directory = fs::metadata(pathx::join(&[&resolved, &entry.name])).ok()?.is_dir();
            }
            if !is_directory {
                return None;
            }
            resolved = pathx::join(&[&resolved, &entry.name]);
        }
        Some(resolved)
    }

    fn format_resolved_directory_prefix(&self, raw_prefix: &str, resolved_dir: &str) -> String {
        if raw_prefix == "~" || raw_prefix.starts_with("~/") {
            let home_relative = pathx::relative(&pathx::resolve(&self.homedir()), resolved_dir);
            return if home_relative.is_empty() { "~/".into() } else { format!("~/{home_relative}/") };
        }
        if pathx::is_absolute_path_like(raw_prefix) {
            return if resolved_dir == "/" { "/".into() } else { format!("{resolved_dir}/") };
        }
        let relative = pathx::relative(&pathx::resolve(&self.base_path), resolved_dir);
        if raw_prefix.starts_with("./") {
            return if relative.is_empty() { "./".into() } else { format!("./{relative}/") };
        }
        if relative.is_empty() { String::new() } else { format!("{relative}/") }
    }

    fn resolve_scoped_fuzzy_query(&self, raw_query: &str) -> Option<ScopedFuzzyQuery> {
        let slash = [raw_query.rfind('/'), raw_query.rfind('\\')].into_iter().flatten().max()?;
        let display_base = &raw_query[..=slash];
        let query = &raw_query[slash + 1..];
        let base_dir = if display_base.starts_with("~/") {
            self.expand_home_path(display_base)
        } else if display_base.starts_with('/') {
            display_base.to_string()
        } else {
            pathx::join(&[&self.base_path, display_base])
        };
        let resolved = Self::resolve_directory_path(&base_dir)?;
        let display_base = self.format_resolved_directory_prefix(display_base, &resolved);
        Some(ScopedFuzzyQuery { base_dir: resolved, query: query.to_string(), display_base })
    }

    fn cached_dir_entries(&mut self, search_dir: &str) -> Option<CachedDirListing> {
        let now = Instant::now();
        let snapshot = |e: &DirCacheEntry| (e.entries.iter().map(|x| (x.name.clone(), x.is_dir, x.is_symlink)).collect::<Vec<_>>(), e.resolved_dir.clone());
        if let Some(c) = self.dir_cache.get(search_dir)
            && now.duration_since(c.timestamp).as_millis() < DIR_CACHE_TTL_MS
        {
            return Some(snapshot(c));
        }
        let resolved_dir = Self::resolve_directory_path(search_dir)?;
        let entries = read_dir_infos(&resolved_dir)?;
        let entry = DirCacheEntry { entries, resolved_dir, timestamp: now };
        let out = snapshot(&entry);
        self.dir_cache.insert(search_dir.to_string(), entry);
        if self.dir_cache.len() > 100 {
            let mut keys: Vec<(String, Instant)> = self.dir_cache.iter().map(|(k, v)| (k.clone(), v.timestamp)).collect();
            keys.sort_by_key(|(_, t)| *t);
            for (k, _) in keys.into_iter().take(50) {
                self.dir_cache.remove(&k);
            }
        }
        Some(out)
    }

    /// 경로 접두에 맞는 파일·디렉터리 제안(디렉터리 먼저, 이름순).
    fn file_suggestions(&mut self, prefix: &str) -> Vec<AutocompleteItem> {
        let p = parse_path_prefix(prefix);
        let raw_prefix = p.raw_prefix;
        let mut expanded_prefix = raw_prefix.to_string();
        if expanded_prefix.starts_with('~') {
            expanded_prefix = self.expand_home_path(&expanded_prefix);
        }
        let is_root_prefix = matches!(raw_prefix, "" | "./" | "../" | "~" | "~/" | "/");
        let home_or_abs = raw_prefix.starts_with('~') || pathx::is_absolute_path_like(&expanded_prefix);
        let (search_dir, search_prefix) = if is_root_prefix || raw_prefix.ends_with('/') {
            let dir = if home_or_abs { expanded_prefix.clone() } else { pathx::join(&[&self.base_path, &expanded_prefix]) };
            (dir, String::new())
        } else {
            let dir = pathx::dirname(&expanded_prefix);
            let file = pathx::basename(&expanded_prefix);
            (if home_or_abs { dir } else { pathx::join(&[&self.base_path, &dir]) }, file)
        };
        let Some((entries, resolved_dir)) = self.cached_dir_entries(&search_dir) else { return Vec::new() };
        let lower_search_prefix = nfc(&search_prefix).to_lowercase();
        let display_directory_prefix = self.format_resolved_directory_prefix(raw_prefix, &resolved_dir);
        let mut suggestions: Vec<AutocompleteItem> = Vec::new();
        for (name, is_dir, is_symlink) in entries {
            if !nfc(&name).to_lowercase().starts_with(&lower_search_prefix) || name == ".git" {
                continue;
            }
            let mut is_directory = is_dir;
            if !is_directory && is_symlink {
                match fs::metadata(pathx::join(&[&resolved_dir, &name])) {
                    Ok(m) => is_directory = m.is_dir(),
                    Err(_) => continue,
                }
            }
            let relative_path = format!("{display_directory_prefix}{name}");
            let path_value = if is_directory { format!("{relative_path}/") } else { relative_path };
            let value = build_completion_value(&path_value, is_directory, p.is_at_prefix, p.is_quoted_prefix);
            suggestions.push(AutocompleteItem {
                value,
                label: format!("{}{}", file_autocomplete_display(&name), if is_directory { "/" } else { "" }),
                ..AutocompleteItem::default()
            });
        }
        suggestions.sort_by(|a, b| {
            let (ad, bd) = (a.value.ends_with('/'), b.value.ends_with('/'));
            bd.cmp(&ad).then_with(|| locale_compare(&a.label, &b.label))
        });
        suggestions
    }

    fn fuzzy_file_suggestions(&mut self, query: &str, is_quoted_prefix: bool) -> Vec<AutocompleteItem> {
        let scoped = self.resolve_scoped_fuzzy_query(query);
        if query.contains('/') && scoped.is_none() {
            return Vec::new();
        }
        let search_path = scoped.as_ref().map_or(self.base_path.clone(), |s| s.base_dir.clone());
        let fuzzy_query = scoped.as_ref().map_or(query.to_string(), |s| s.query.clone());
        let Some(matches) = fuzzy_find(&FuzzyFindOptions { query: fuzzy_query.clone(), path: search_path, hidden: true, gitignore: true, max_results: 100 }) else {
            return Vec::new();
        };
        static GIT: OnceLock<Regex> = OnceLock::new();
        let git = GIT.get_or_init(|| re(r"(^|/)\.git(/|$)".into()));
        let normalized_query = normalize_fuzzy_text(&fuzzy_query);
        let filtered = matches.into_iter().filter(|m| {
            let p = m.path.strip_suffix('/').unwrap_or(&m.path);
            let normalized = p.replace('\\', "/");
            if git.is_match(&normalized) {
                return false;
            }
            normalized_query.is_empty() || autocomplete_fuzzy_match(&normalized_query, &normalize_fuzzy_text(&normalized))
        });
        let mut suggestions = Vec::new();
        for m in filtered.take(20) {
            let without_slash = if m.is_directory { &m.path[..m.path.len() - 1] } else { &m.path[..] };
            let display_path = match &scoped {
                Some(s) if s.display_base == "/" => format!("/{without_slash}"),
                Some(s) => format!("{}{without_slash}", s.display_base),
                None => without_slash.to_string(),
            };
            let entry_name = pathx::basename(without_slash);
            let completion_path = if m.is_directory { format!("{display_path}/") } else { display_path.clone() };
            suggestions.push(AutocompleteItem {
                value: build_completion_value(&completion_path, m.is_directory, true, is_quoted_prefix),
                label: format!("{}{}", file_autocomplete_display(&entry_name), if m.is_directory { "/" } else { "" }),
                description: Some(file_autocomplete_display(&display_path)),
                hint: None,
            });
        }
        suggestions
    }

    fn at_file_suggestions(&mut self, at_prefix: &str) -> Vec<AutocompleteItem> {
        let prefix_suggestions = self.file_suggestions(at_prefix);
        let p = parse_path_prefix(at_prefix);
        if p.raw_prefix.is_empty() {
            return prefix_suggestions.into_iter().take(MAX_AUTOCOMPLETE_SUGGESTIONS).collect();
        }
        let fuzzy = self.fuzzy_file_suggestions(p.raw_prefix, p.is_quoted_prefix);
        let mut seen: std::collections::HashSet<String> = fuzzy.iter().map(|i| i.value.clone()).collect();
        let mut out = fuzzy;
        for item in prefix_suggestions {
            if seen.insert(item.value.clone()) {
                out.push(item);
            }
        }
        out.truncate(MAX_AUTOCOMPLETE_SUGGESTIONS);
        out
    }

    fn find_command(&self, name: &str) -> Option<&CommandEntry> {
        self.commands.iter().find(|c| c.name() == name)
    }
}

fn read_dir_infos(dir: &str) -> Option<Vec<DirEntryInfo>> {
    let rd = fs::read_dir(dir).ok()?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
        let Ok(ft) = e.file_type() else { continue };
        out.push(DirEntryInfo { name, is_dir: ft.is_dir(), is_symlink: ft.is_symlink() });
    }
    Some(out)
}

impl AutocompleteProvider for CombinedAutocompleteProvider {
    fn get_suggestions(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<AutocompleteSuggestions> {
        let current_line = lines.get(cursor_line).map_or("", String::as_str);
        let text_before_cursor = &current_line[..cursor_col.min(current_line.len())];

        if let Some(at_prefix) = Self::extract_at_prefix(text_before_cursor) {
            let suggestions = self.at_file_suggestions(&at_prefix);
            if suggestions.is_empty() {
                return None;
            }
            return Some(AutocompleteSuggestions { items: suggestions, prefix: at_prefix, kind: Some(SuggestionKind::Default) });
        }

        if is_slash_command_prompt_start(lines, cursor_line, text_before_cursor) {
            let command_text = js_trim_start(text_before_cursor);
            let Some(space_index) = command_text.find(' ') else {
                let matches = self.command_name_suggestions(&command_text[1..]);
                if matches.is_empty() {
                    return None;
                }
                return Some(AutocompleteSuggestions { items: matches, prefix: command_text.to_string(), kind: Some(SuggestionKind::SlashCommand) });
            };
            let command_name = &command_text[1..space_index];
            let argument_text = &command_text[space_index + 1..];
            let Some(CommandEntry::Slash(cmd)) = self.find_command(command_name) else { return None };
            let f = cmd.get_argument_completions.as_ref()?;
            let items = f(argument_text)?;
            if items.is_empty() {
                return None;
            }
            return Some(AutocompleteSuggestions { items, prefix: argument_text.to_string(), kind: Some(SuggestionKind::Default) });
        }

        let path_match = Self::extract_path_prefix(text_before_cursor, false)?;
        let suggestions = self.file_suggestions(&path_match);
        if suggestions.is_empty() {
            return None;
        }
        Some(AutocompleteSuggestions { items: suggestions, prefix: path_match, kind: Some(SuggestionKind::Default) })
    }

    fn apply_completion(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize, item: &AutocompleteItem, prefix: &str) -> CompletionResult {
        let current_line = lines.get(cursor_line).map_or("", String::as_str);
        let cursor_col = cursor_col.min(current_line.len());
        let before_prefix = &current_line[..cursor_col.saturating_sub(prefix.len())];
        let after_cursor = &current_line[cursor_col..];
        let replace = |new_line: String, col: usize| {
            let mut new_lines = lines.to_vec();
            new_lines[cursor_line] = new_line;
            CompletionResult { lines: new_lines, cursor_line, cursor_col: col, on_applied: None }
        };

        let is_slash_command = prefix.starts_with('/') && !prefix[1..].contains('/') && js_trim(before_prefix).is_empty();
        if is_slash_command {
            return replace(format!("{before_prefix}/{} {after_cursor}", item.value), before_prefix.len() + item.value.len() + 2);
        }
        if prefix.starts_with('@') {
            return replace(format!("{before_prefix}{} {after_cursor}", item.value), before_prefix.len() + item.value.len() + 1);
        }
        replace(format!("{before_prefix}{}{after_cursor}", item.value), before_prefix.len() + item.value.len())
    }

    fn get_inline_hint(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<String> {
        let current_line = lines.get(cursor_line).map_or("", String::as_str);
        let text_before_cursor = &current_line[..cursor_col.min(current_line.len())];
        if !text_before_cursor.starts_with('/') {
            return None;
        }
        let space_index = text_before_cursor.find(' ')?;
        let command_name = &text_before_cursor[1..space_index];
        let argument_text = &text_before_cursor[space_index + 1..];
        match self.find_command(command_name)? {
            CommandEntry::Slash(c) => c.get_inline_hint.as_ref().and_then(|f| f(argument_text)),
            CommandEntry::Item(_) => None,
        }
    }

    fn try_sync_slash_completion(&mut self, text_before_cursor: &str) -> Option<SyncSlashCompletion> {
        let command_text = js_trim_start(text_before_cursor);
        if !command_text.starts_with('/') || command_text.len() <= 1 || command_text.contains(' ') {
            return None;
        }
        let matches = self.command_name_suggestions(&command_text[1..]);
        if matches.is_empty() {
            return None;
        }
        Some(SyncSlashCompletion { items: matches, prefix: command_text.to_string() })
    }

    fn supports_force_file_suggestions(&self) -> bool {
        true
    }

    fn get_force_file_suggestions(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<ForceSuggestions> {
        let current_line = lines.get(cursor_line).map_or("", String::as_str);
        let text_before_cursor = &current_line[..cursor_col.min(current_line.len())];
        let trimmed = js_trim(text_before_cursor);
        if trimmed.starts_with('/') && !trimmed.contains(' ') {
            return None;
        }
        if let Some(at_prefix) = Self::extract_at_prefix(text_before_cursor) {
            let suggestions = self.at_file_suggestions(&at_prefix);
            if suggestions.is_empty() {
                return None;
            }
            return Some(ForceSuggestions { items: suggestions, prefix: at_prefix });
        }
        let path_match = Self::extract_path_prefix(text_before_cursor, true)?;
        let suggestions = self.file_suggestions(&path_match);
        if suggestions.is_empty() {
            return None;
        }
        Some(ForceSuggestions { items: suggestions, prefix: path_match })
    }

    fn should_trigger_file_completion(&self, lines: &[String], cursor_line: usize, cursor_col: usize) -> bool {
        let current_line = lines.get(cursor_line).map_or("", String::as_str);
        let text_before_cursor = &current_line[..cursor_col.min(current_line.len())];
        let trimmed = js_trim(text_before_cursor);
        !(trimmed.starts_with('/') && !trimmed.contains(' '))
    }
}

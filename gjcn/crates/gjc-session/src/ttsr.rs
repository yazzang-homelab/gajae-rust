//! Time Traveling Stream Rules(TTSR) 관리자. 원본 `export/ttsr.ts`의 `TtsrManager`.
//!
//! 규칙의 정규식 조건을 스트림 조각(본문·생각·도구 인자)이 쌓인 버퍼에 대어 보고, 걸린 규칙을 돌려준다.
//! 반복 억제(once/after-gap)·범위(scope)·전역 경로 glob도 원본과 같다.
//!
//! `astCondition` 규칙은 도구 호출이 실행되기 전에 그 호출이 새로 넣는 소스(도구의 `matcher_entries`/`matcher_digest`)를
//! 구조 검색(`gjc_ast::native::ast_match`, 원본 `astMatch`)으로 검사한다(`check_ast_snapshot`, 원본 `checkAstSnapshot`).
//! 검사를 부르는 쪽은 `gjc-cli`의 도구 호출 전 훅(`ttsr_runtime`, 원본 `#ttsrBeforeToolCall`)이다.
//! JS `RegExp` 대신 `fancy-regex`(역참조·둘러보기 지원)를 쓴다.

use std::collections::HashMap;

use fancy_regex::Regex;
use globset::{Glob, GlobMatcher};
use gjc_tools::rules::Rule;

const SAFE_REGEX_WINDOW_CAP: usize = 4096;
const SAFE_REGEX_WINDOW_MULTIPLIER: usize = 4;

/// JS `String.prototype.trim` whitespace set (kept local so `ttsr` has no dependency on removed `hashline`).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '\t' | '\n'
                | '\u{b}'
                | '\u{c}'
                | '\r'
                | ' '
                | '\u{a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

/// 원본 `TtsrMatchSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchSource {
    Text,
    Thinking,
    Tool,
}

/// 원본 `TtsrMatchContext`.
#[derive(Debug, Clone)]
pub struct MatchContext {
    pub source: MatchSource,
    pub tool_name: Option<String>,
    pub file_paths: Vec<String>,
    pub stream_key: Option<String>,
}

impl MatchContext {
    pub fn text() -> Self {
        Self { source: MatchSource::Text, tool_name: None, file_paths: Vec::new(), stream_key: None }
    }
    pub fn thinking() -> Self {
        Self { source: MatchSource::Thinking, tool_name: None, file_paths: Vec::new(), stream_key: None }
    }
}

/// 원본 `TtsrSettings`(기본값 채움).
#[derive(Debug, Clone, PartialEq)]
pub struct TtsrSettings {
    pub enabled: bool,
    /// `discard` | `keep`
    pub context_mode: String,
    /// `never` | `prose-only` | `tool-only` | `always`
    pub interrupt_mode: String,
    /// `once` | `after-gap`
    pub repeat_mode: String,
    pub repeat_gap: u64,
}

impl Default for TtsrSettings {
    fn default() -> Self {
        Self { enabled: true, context_mode: "discard".into(), interrupt_mode: "always".into(), repeat_mode: "once".into(), repeat_gap: 10 }
    }
}

impl TtsrSettings {
    /// 설정 `ttsr.*`(원본 `settings.getGroup("ttsr")`); 값이 없거나 허용 밖이면 기본값.
    pub fn from_settings(settings: &crate::settings::Settings) -> Self {
        let d = Self::default();
        let pick = |key: &str, allowed: &[&str], default: String| match settings.get_str(key) {
            Some(v) if allowed.contains(&v) => v.to_string(),
            _ => default,
        };
        Self {
            enabled: settings.get_bool("ttsr.enabled").unwrap_or(d.enabled),
            context_mode: pick("ttsr.contextMode", &["discard", "keep"], d.context_mode),
            interrupt_mode: pick("ttsr.interruptMode", &["never", "prose-only", "tool-only", "always"], d.interrupt_mode),
            repeat_mode: pick("ttsr.repeatMode", &["once", "after-gap"], d.repeat_mode),
            repeat_gap: settings.get_i64("ttsr.repeatGap").and_then(|n| u64::try_from(n).ok()).unwrap_or(d.repeat_gap),
        }
    }
}

struct ToolScope {
    tool_name: Option<String>,
    path_glob: Option<GlobMatcher>,
}

struct Scope {
    allow_text: bool,
    allow_thinking: bool,
    allow_any_tool: bool,
    tool_scopes: Vec<ToolScope>,
}

impl Scope {
    fn reachable(&self) -> bool {
        self.allow_text || self.allow_thinking || self.allow_any_tool || !self.tool_scopes.is_empty()
    }
}

struct Entry {
    rule: Rule,
    conditions: Vec<Regex>,
    windows: Vec<Option<usize>>,
    /// `astCondition` 패턴(없으면 빈 목록).
    ast_conditions: Vec<String>,
    scope: Scope,
    global_globs: Vec<GlobMatcher>,
}

/// 원본 `TtsrInjectionRecord`.
#[derive(Debug, Clone, PartialEq)]
pub struct InjectionRecord {
    pub name: String,
    pub last_injected_at: u64,
    pub repeat_mode: Option<String>,
    pub repeat_gap: Option<u64>,
}

/// 원본 `TtsrAstConditionDiagnostic`: 대상 언어에서 패턴이 구문 오류로 컴파일되지 않거나 ERROR 노드인 경우의 기록.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstConditionDiagnostic {
    pub rule_name: String,
    pub lang: String,
    pub patterns: Vec<String>,
    pub parse_errors: Vec<String>,
}

/// 원본 `SOURCE_SYNTAX_PARSE_ERROR`: 소스(패턴이 아니라)의 구문 오류는 진단에 넣지 않는다.
const SOURCE_SYNTAX_PARSE_ERROR: &str = "parse error (syntax tree contains error nodes)";

pub struct TtsrManager {
    settings: TtsrSettings,
    /// 등록 순서를 지키는 규칙 목록(원본 `Map` 삽입 순서).
    rules: Vec<Entry>,
    records: HashMap<String, InjectionRecord>,
    buffers: HashMap<String, String>,
    /// 버퍼 키별로 마지막에 검사한 소스(원본 `#lastAstSnapshots`). 같은 소스를 다시 검사하지 않는다.
    last_ast_snapshots: HashMap<String, String>,
    /// 관찰한 패턴 구문 문제(원본 `#astConditionDiagnostics`, 규칙·언어당 한 번).
    ast_diagnostics: Vec<AstConditionDiagnostic>,
    message_count: u64,
}

fn compile_glob(pattern: &str) -> Option<GlobMatcher> {
    Glob::new(pattern).ok().map(|g| g.compile_matcher())
}

/// 원본 `#conditionWindow`: 한정자·앵커·둘러보기·역참조가 없는 패턴만 끝 창으로 줄여 본다.
fn condition_window(source: &str) -> Option<usize> {
    if source.is_empty() || source.chars().count() > SAFE_REGEX_WINDOW_CAP {
        return None;
    }
    let b: Vec<char> = source.chars().collect();
    for (i, c) in b.iter().enumerate() {
        match c {
            '$' | '^' | '*' | '+' | '{' => return None,
            '\\' => {
                if let Some(n) = b.get(i + 1)
                    && matches!(n, 'b' | 'B' | 'A' | 'Z' | 'z' | '1'..='9')
                {
                    return None;
                }
            }
            '(' if b.get(i + 1) == Some(&'?') => return None,
            _ => {}
        }
    }
    Some((source.chars().count() * SAFE_REGEX_WINDOW_MULTIPLIER).clamp(1, SAFE_REGEX_WINDOW_CAP))
}

/// 원본 `#parseToolScopeToken`의 정규식 `^(?:(tool)(?::(name))?|(bare))(?:\((path)\))?$`(대소문자 무시).
fn parse_tool_scope_token(token: &str) -> Option<ToolScope> {
    let (head, path) = match token.find('(') {
        Some(i) => {
            if !token.ends_with(')') {
                return None;
            }
            let inner = &token[i + 1..token.len() - 1];
            if inner.is_empty() || inner.contains(')') {
                return None;
            }
            (&token[..i], Some(inner.trim()))
        }
        None => (token, None),
    };
    let name_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let lower = head.to_ascii_lowercase();
    let tool_name = if lower == "tool" {
        None
    } else if let Some(rest) = lower.strip_prefix("tool:") {
        if !name_ok(rest) {
            return None;
        }
        Some(rest.to_string())
    } else {
        if !name_ok(&lower) {
            return None;
        }
        Some(lower)
    };
    match path.filter(|p| !p.is_empty()) {
        None => {
            if path.is_some() {
                // `(\s)` 같은 공백뿐인 경로는 원본에서 경로 없음으로 취급된다.
            }
            Some(ToolScope { tool_name, path_glob: None })
        }
        Some(p) => Some(ToolScope { tool_name, path_glob: Some(compile_glob(p)?) }),
    }
}

fn build_scope(rule: &Rule) -> Scope {
    let Some(tokens) = rule.scope.as_ref().filter(|s| !s.is_empty()) else {
        return Scope { allow_text: true, allow_thinking: false, allow_any_tool: true, tool_scopes: Vec::new() };
    };
    let mut scope = Scope { allow_text: false, allow_thinking: false, allow_any_tool: false, tool_scopes: Vec::new() };
    for raw in tokens {
        let token = js_trim(raw);
        if token.is_empty() {
            continue;
        }
        match token.to_lowercase().as_str() {
            "text" => scope.allow_text = true,
            "thinking" => scope.allow_thinking = true,
            "tool" | "toolcall" => scope.allow_any_tool = true,
            _ => match parse_tool_scope_token(token) {
                None => {}
                Some(ts) if ts.tool_name.is_none() && ts.path_glob.is_none() => scope.allow_any_tool = true,
                Some(ts) => scope.tool_scopes.push(ts),
            },
        }
    }
    scope
}

fn compile_entry(rule: &Rule) -> Option<Entry> {
    let mut conditions = Vec::new();
    let mut windows = Vec::new();
    for pattern in rule.condition.iter().flatten() {
        if let Ok(re) = Regex::new(pattern) {
            windows.push(condition_window(pattern));
            conditions.push(re);
        }
    }
    let ast_conditions: Vec<String> = rule.ast_condition.clone().unwrap_or_default();
    if conditions.is_empty() && ast_conditions.is_empty() {
        return None;
    }
    let scope = build_scope(rule);
    if !scope.reachable() {
        return None;
    }
    let global_globs = rule
        .globs
        .iter()
        .flatten()
        .map(|g| js_trim(g))
        .filter(|g| !g.is_empty())
        .filter_map(compile_glob)
        .collect();
    Some(Entry { rule: rule.clone(), conditions, windows, ast_conditions, scope, global_globs })
}

/// 원본 `addRule`이 (TTSR가 켜져 있다고 보고) 이 규칙을 받아들이는가. 중복 이름 검사는 관리자 쪽이 한다.
pub fn accepts_rule(rule: &Rule) -> bool {
    compile_entry(rule).is_some()
}

fn matches_glob(glob: &GlobMatcher, file_paths: &[String]) -> bool {
    for p in file_paths {
        let normalized = p.replace('\\', "/");
        if glob.is_match(&normalized) {
            return true;
        }
        if let Some(i) = normalized.rfind('/')
            && glob.is_match(&normalized[i + 1..])
        {
            return true;
        }
    }
    false
}

fn last_chars(s: &str, n: usize) -> &str {
    let total = s.chars().count();
    if total <= n {
        return s;
    }
    let skip = total - n;
    let idx = s.char_indices().nth(skip).map_or(s.len(), |(i, _)| i);
    &s[idx..]
}

impl TtsrManager {
    pub fn new(settings: TtsrSettings) -> Self {
        Self { settings, rules: Vec::new(), records: HashMap::new(), buffers: HashMap::new(), last_ast_snapshots: HashMap::new(), ast_diagnostics: Vec::new(), message_count: 0 }
    }

    pub fn settings(&self) -> &TtsrSettings {
        &self.settings
    }

    /// 원본 `addRule`.
    pub fn add_rule(&mut self, rule: &Rule) -> bool {
        if !self.settings.enabled || self.rules.iter().any(|e| e.rule.name == rule.name) {
            return false;
        }
        match compile_entry(rule) {
            Some(entry) => {
                self.rules.push(entry);
                true
            }
            None => false,
        }
    }

    /// 원본 `#shouldInterruptForTtsrMatch`: 걸린 규칙 중 하나라도 이 출처에서 끊도록 설정돼 있으면 참.
    pub fn should_interrupt(&self, matches: &[Rule], source: MatchSource) -> bool {
        matches.iter().any(|rule| {
            let mode = rule.interrupt_mode.as_deref().unwrap_or(&self.settings.interrupt_mode);
            match mode {
                "prose-only" => matches!(source, MatchSource::Text | MatchSource::Thinking),
                "tool-only" => source == MatchSource::Tool,
                "always" => true,
                _ => false,
            }
        })
    }

    pub fn has_rules(&self) -> bool {
        self.settings.enabled && !self.rules.is_empty()
    }

    pub fn has_ast_rules(&self) -> bool {
        self.settings.enabled && self.rules.iter().any(|e| !e.ast_conditions.is_empty())
    }

    fn can_trigger(&self, name: &str) -> bool {
        let Some(record) = self.records.get(name) else { return true };
        let entry = self.rules.iter().find(|e| e.rule.name == name);
        let mode = entry.and_then(|e| e.rule.repeat_mode.clone()).or_else(|| record.repeat_mode.clone()).unwrap_or_else(|| self.settings.repeat_mode.clone());
        if mode == "once" {
            return false;
        }
        let gap = entry.and_then(|e| e.rule.repeat_gap).or(record.repeat_gap).unwrap_or(self.settings.repeat_gap);
        self.message_count.saturating_sub(record.last_injected_at) >= gap
    }

    fn buffer_key(ctx: &MatchContext) -> String {
        if let Some(k) = ctx.stream_key.as_deref().filter(|k| !k.trim().is_empty()) {
            return k.to_string();
        }
        match ctx.source {
            MatchSource::Text => "text".into(),
            MatchSource::Thinking => "thinking".into(),
            MatchSource::Tool => match ctx.tool_name.as_deref().map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()) {
                Some(t) => format!("tool:{t}"),
                None => "tool".into(),
            },
        }
    }

    fn matches_scope(entry: &Entry, ctx: &MatchContext) -> bool {
        match ctx.source {
            MatchSource::Text => return entry.scope.allow_text,
            MatchSource::Thinking => return entry.scope.allow_thinking,
            MatchSource::Tool => {}
        }
        if entry.scope.allow_any_tool {
            return true;
        }
        let tool = ctx.tool_name.as_deref().map(|t| t.trim().to_lowercase());
        entry.scope.tool_scopes.iter().any(|ts| {
            if ts.tool_name.is_some() && ts.tool_name != tool {
                return false;
            }
            ts.path_glob.as_ref().is_none_or(|g| matches_glob(g, &ctx.file_paths))
        })
    }

    /// 원본 `#matchesGlobalPaths`.
    fn matches_global_paths(entry: &Entry, ctx: &MatchContext) -> bool {
        entry.global_globs.is_empty() || entry.global_globs.iter().any(|g| matches_glob(g, &ctx.file_paths))
    }

    /// 원본 `getAstConditionDiagnostics`.
    pub fn ast_condition_diagnostics(&self) -> &[AstConditionDiagnostic] {
        &self.ast_diagnostics
    }

    /// 원본 `#deriveLang`: 후보 파일 경로의 첫 확장자(소문자, 점 제외)를 ast-grep 언어 별칭으로 쓴다.
    fn derive_lang(file_paths: &[String]) -> Option<String> {
        for file_path in file_paths {
            let normalized = file_path.replace('\\', "/");
            let base = normalized.rsplit('/').next().unwrap_or("");
            // Node `path.extname`: 마지막 점부터, 이름이 점으로 시작하는 점 하나뿐이면 확장자 없음.
            let ext = match base.rfind('.') {
                Some(i) if i > 0 => &base[i..],
                _ => "",
            };
            if ext.chars().count() > 1 {
                return Some(ext[1..].to_lowercase());
            }
        }
        None
    }

    /// 원본 `#recordAstConditionDiagnostics`.
    fn record_ast_diagnostics(&mut self, rule_name: &str, patterns: &[String], lang: &str, parse_errors: Option<&[String]>) {
        let pattern_errors: Vec<String> = parse_errors.unwrap_or_default().iter().filter(|e| e.as_str() != SOURCE_SYNTAX_PARSE_ERROR).cloned().collect();
        if pattern_errors.is_empty() || self.ast_diagnostics.iter().any(|d| d.rule_name == rule_name && d.lang == lang) {
            return;
        }
        self.ast_diagnostics.push(AstConditionDiagnostic { rule_name: rule_name.to_string(), lang: lang.to_string(), patterns: patterns.to_vec(), parse_errors: pattern_errors });
    }

    /// 원본 `checkAstSnapshot`: 도구 인자가 실행 전에 넣을 소스를 `astCondition` 규칙에 구조 검색으로 대어 걸린 규칙을 등록 순서로 돌려준다.
    /// 언어를 경로 확장자에서 못 얻거나 같은 버퍼 키에 같은 소스를 이미 검사했으면 비어 있다. `cancelled`가 참이 되면 비어 있다.
    pub fn check_ast_snapshot(&mut self, snapshot: &str, ctx: &MatchContext, cancelled: &dyn Fn() -> bool) -> Vec<Rule> {
        if !self.settings.enabled || ctx.source != MatchSource::Tool || cancelled() {
            return Vec::new();
        }
        let Some(lang) = Self::derive_lang(&ctx.file_paths) else { return Vec::new() };
        let candidates: Vec<(Rule, Vec<String>)> = self
            .rules
            .iter()
            .filter(|e| !e.ast_conditions.is_empty() && self.can_trigger(&e.rule.name) && Self::matches_scope(e, ctx) && Self::matches_global_paths(e, ctx))
            .map(|e| (e.rule.clone(), e.ast_conditions.clone()))
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let key = Self::buffer_key(ctx);
        if self.last_ast_snapshots.get(&key).is_some_and(|last| last == snapshot) {
            return Vec::new();
        }
        self.last_ast_snapshots.insert(key, snapshot.to_string());
        let mut matches = Vec::new();
        for (rule, patterns) in candidates {
            let options = gjc_ast::native::MatchOptions {
                source: snapshot.to_string(),
                lang: lang.clone(),
                patterns: patterns.clone(),
                strictness: Some(gjc_ast::ops::AstMatchStrictness::Smart),
                limit: Some(1),
                ..Default::default()
            };
            // 일치 검사 실패(언어 미지원 등)는 일치 없음으로 본다(원본: 경고만 남기고 false).
            let matched = match gjc_ast::native::ast_match(options, cancelled) {
                Ok(result) => {
                    if !cancelled() {
                        self.record_ast_diagnostics(&rule.name, &patterns, &lang, result.parse_errors.as_deref());
                    }
                    result.total_matches > 0
                }
                Err(_) => false,
            };
            if cancelled() {
                return Vec::new();
            }
            if matched {
                matches.push(rule);
            }
        }
        matches
    }

    fn collect_matches(&self, buffer: &str, ctx: &MatchContext, complete: bool) -> Vec<Rule> {
        let mut matches = Vec::new();
        for entry in &self.rules {
            if !self.can_trigger(&entry.rule.name) || !Self::matches_scope(entry, ctx) {
                continue;
            }
            if !Self::matches_global_paths(entry, ctx) {
                continue;
            }
            let hit = entry.conditions.iter().zip(&entry.windows).any(|(re, window)| {
                let target = match window {
                    _ if complete => buffer,
                    None => buffer,
                    Some(w) => last_chars(buffer, *w),
                };
                re.is_match(target).unwrap_or(false)
            });
            if hit {
                matches.push(entry.rule.clone());
            }
        }
        matches
    }

    /// 원본 `checkDelta`: 조각을 범위별 버퍼에 이어 붙이고 걸린 규칙을 등록 순서로 돌려준다.
    pub fn check_delta(&mut self, delta: &str, ctx: &MatchContext) -> Vec<Rule> {
        if !self.settings.enabled {
            return Vec::new();
        }
        let key = Self::buffer_key(ctx);
        let buffer = self.buffers.entry(key).or_default();
        buffer.push_str(delta);
        let buffer = buffer.clone();
        self.collect_matches(&buffer, ctx, false)
    }

    /// 원본 `checkSnapshot`: 완성된 스냅샷(예: 확정된 도구 인자) 전체를 대상으로 모든 규칙을 검사한다.
    /// `check_delta`와 달리 꼬리 창(`conditionWindow`)으로 자르지 않고 전체 문자열을 훑으며,
    /// 스트림 버퍼를 읽거나 쓰지 않는다.
    pub fn check_snapshot(&self, snapshot: &str, ctx: &MatchContext) -> Vec<Rule> {
        if !self.settings.enabled {
            return Vec::new();
        }
        self.collect_matches(snapshot, ctx, true)
    }

    /// 원본 `markInjectedByNames`.
    pub fn mark_injected_by_names(&mut self, names: &[String]) {
        self.mark_injected_by_names_at(names, self.message_count);
    }

    /// 원본 `markInjectedByNamesAt`: 지정한 메시지 수(`message_count`) 시점에 주입된 것으로 기록한다(복구·조정용).
    pub fn mark_injected_by_names_at(&mut self, names: &[String], message_count: u64) {
        for raw in names {
            let name = js_trim(raw);
            if name.is_empty() {
                continue;
            }
            let entry = self.rules.iter().find(|e| e.rule.name == name);
            let record = InjectionRecord {
                name: name.to_string(),
                last_injected_at: message_count,
                repeat_mode: Some(entry.and_then(|e| e.rule.repeat_mode.clone()).unwrap_or_else(|| self.settings.repeat_mode.clone())),
                repeat_gap: Some(entry.and_then(|e| e.rule.repeat_gap).unwrap_or(self.settings.repeat_gap)),
            };
            self.records.insert(name.to_string(), record);
        }
    }

    /// 원본 `releaseInjected`: 잠정으로 건 주입 표시를 이전 기록으로 되돌린다(없었으면 지운다).
    pub fn release_injected(&mut self, name: &str, previous: Option<InjectionRecord>) {
        let name = js_trim(name);
        if name.is_empty() {
            return;
        }
        match previous {
            Some(record) => {
                self.records.insert(name.to_string(), record);
            }
            None => {
                self.records.remove(name);
            }
        }
    }

    pub fn injected_records(&self) -> Vec<InjectionRecord> {
        let mut v: Vec<_> = self.records.values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// 새 턴 시작: 스트림 버퍼를 비운다.
    pub fn reset_buffer(&mut self) {
        self.buffers.clear();
        self.last_ast_snapshots.clear();
    }

    pub fn increment_message_count(&mut self) {
        self.message_count += 1;
    }

    pub fn message_count(&self) -> u64 {
        self.message_count
    }

    /// 원본 `restoreMessageCount`: 세션 재개 시 메시지 카운터를 복원한다.
    pub fn restore_message_count(&mut self, message_count: u64) {
        if !self.settings.enabled {
            return;
        }
        self.message_count = message_count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, cond: &str) -> Rule {
        Rule { name: name.into(), condition: Some(vec![cond.into()]), ..Rule::default() }
    }

    #[test]
    fn 본문_조각이_쌓여_걸리고_once는_한번만() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        assert!(m.add_rule(&rule("r", "foo\\d")));
        assert!(!m.add_rule(&rule("r", "x")));
        assert!(m.check_delta("fo", &MatchContext::text()).is_empty());
        assert_eq!(m.check_delta("o1", &MatchContext::text()).len(), 1);
        m.mark_injected_by_names(&["r".into()]);
        assert!(m.check_delta("foo2", &MatchContext::text()).is_empty());
    }

    #[test]
    fn 기본_범위는_본문과_도구이고_생각은_빠진다() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        m.add_rule(&rule("r", "x"));
        assert!(m.check_delta("x", &MatchContext::thinking()).is_empty());
        let tool = MatchContext { source: MatchSource::Tool, tool_name: Some("edit".into()), file_paths: vec![], stream_key: None };
        assert_eq!(m.check_delta("x", &tool).len(), 1);
    }

    #[test]
    fn after_gap은_간격이_차야_다시_걸린다() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        let mut r = rule("r", "x");
        r.repeat_mode = Some("after-gap".into());
        r.repeat_gap = Some(2);
        m.add_rule(&r);
        m.mark_injected_by_names(&["r".into()]);
        assert!(m.check_delta("x", &MatchContext::text()).is_empty());
        m.increment_message_count();
        m.increment_message_count();
        m.reset_buffer();
        assert_eq!(m.check_delta("x", &MatchContext::text()).len(), 1);
    }

    #[test]
    fn 도구_범위_경로_glob과_받아들임_검사() {
        let mut r = rule("g", "x");
        r.scope = Some(vec!["tool:edit(*.rs)".into()]);
        assert!(accepts_rule(&r));
        let mut m = TtsrManager::new(TtsrSettings::default());
        m.add_rule(&r);
        let ctx = |p: &str| MatchContext { source: MatchSource::Tool, tool_name: Some("edit".into()), file_paths: vec![p.into()], stream_key: None };
        assert!(m.check_delta("x", &ctx("a/b.ts")).is_empty());
        m.reset_buffer();
        assert_eq!(m.check_delta("x", &ctx("a/b.rs")).len(), 1);
        assert!(!accepts_rule(&rule("bad", "(")));
        let mut off = TtsrManager::new(TtsrSettings { enabled: false, ..TtsrSettings::default() });
        assert!(!off.add_rule(&rule("r", "x")));
    }

    fn ast_rule(name: &str, pattern: &str) -> Rule {
        Rule { name: name.into(), ast_condition: Some(vec![pattern.into()]), ..Rule::default() }
    }

    fn tool_ctx(tool: &str, path: &str, key: &str) -> MatchContext {
        MatchContext { source: MatchSource::Tool, tool_name: Some(tool.into()), file_paths: vec![path.into()], stream_key: Some(key.into()) }
    }

    fn live() -> bool {
        false
    }

    #[test]
    fn ast_규칙은_받아들이고_ast_규칙만_구조_검색_대상이다() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        assert!(!m.has_ast_rules());
        assert!(m.add_rule(&rule("text", "x")));
        assert!(!m.has_ast_rules());
        assert!(m.add_rule(&ast_rule("ast", "console.log($$$)")));
        assert!(m.has_ast_rules());
        // 정규식 조건이 없는 규칙은 스트림 조각에는 걸리지 않는다.
        assert!(m.check_delta("console.log(1)", &tool_ctx("edit", "a.ts", "toolcall:1")).is_empty());
        let off = TtsrManager::new(TtsrSettings { enabled: false, ..TtsrSettings::default() });
        assert!(!off.has_ast_rules());
    }

    #[test]
    fn 구조_검색은_도구_출처의_소스에서_일치할_때만_규칙을_돌려준다() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        m.add_rule(&ast_rule("no-console", "console.log($$$)"));
        let hit = m.check_ast_snapshot("function f() {\n  console.log(1, 2);\n}\n", &tool_ctx("edit", "src/a.ts", "toolcall:1"), &live);
        assert_eq!(hit.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["no-console"]);
        // 문자열 안의 글은 호출이 아니다. 같은 키에 같은 소스는 다시 검사하지 않고, 다른 소스는 검사한다.
        assert!(m.check_ast_snapshot("const s = \"console.log(1)\";", &tool_ctx("edit", "src/a.ts", "toolcall:2"), &live).is_empty());
        assert!(m.check_ast_snapshot("function f() {\n  console.log(1, 2);\n}\n", &tool_ctx("edit", "src/a.ts", "toolcall:1"), &live).is_empty());
        assert_eq!(m.check_ast_snapshot("console.log(3)", &tool_ctx("edit", "src/a.ts", "toolcall:3"), &live).len(), 1);
        // 새 턴(`reset_buffer`) 뒤에는 같은 소스도 다시 본다.
        assert!(m.check_ast_snapshot("console.log(3)", &tool_ctx("edit", "src/a.ts", "toolcall:3"), &live).is_empty());
        m.reset_buffer();
        assert_eq!(m.check_ast_snapshot("console.log(3)", &tool_ctx("edit", "src/a.ts", "toolcall:3"), &live).len(), 1);
    }

    #[test]
    fn 구조_검색은_언어_범위_경로_반복_취소를_따른다() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        let mut scoped = ast_rule("scoped", "console.log($$$)");
        scoped.scope = Some(vec!["tool:edit(*.ts)".into()]);
        m.add_rule(&scoped);
        let src = "console.log(1)";
        // 확장자가 없거나 지원하지 않는 언어, 범위 밖 도구·경로, 도구가 아닌 출처는 걸리지 않는다.
        assert!(m.check_ast_snapshot(src, &tool_ctx("edit", "Makefile", "k1"), &live).is_empty());
        assert!(m.check_ast_snapshot(src, &tool_ctx("edit", "a.zzz", "k2"), &live).is_empty());
        assert!(m.check_ast_snapshot(src, &tool_ctx("write", "a.ts", "k3"), &live).is_empty());
        assert!(m.check_ast_snapshot(src, &tool_ctx("edit", "a.rs", "k4"), &live).is_empty());
        assert!(m.check_ast_snapshot(src, &MatchContext::text(), &live).is_empty());
        assert!(m.check_ast_snapshot(src, &tool_ctx("edit", "a.ts", "k5"), &|| true).is_empty());
        // 경로 후보가 여럿이면 첫 확장자를 쓴다. `.d.ts`는 `ts`.
        let two = MatchContext { file_paths: vec!["./x.d.ts".into(), "y.py".into()], ..tool_ctx("edit", "", "k6") };
        assert_eq!(m.check_ast_snapshot(src, &two, &live).len(), 1);
        // once: 주입이 표시되면 다시 걸리지 않는다.
        m.mark_injected_by_names(&["scoped".into()]);
        assert!(m.check_ast_snapshot("console.log(2)", &tool_ctx("edit", "a.ts", "k7"), &live).is_empty());
    }

    #[test]
    fn 패턴_구문_문제는_규칙과_언어당_한_번만_진단에_남는다() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        m.add_rule(&ast_rule("bad", "function ("));
        m.check_ast_snapshot("let x = 1;", &tool_ctx("edit", "a.ts", "k1"), &live);
        m.check_ast_snapshot("let y = 2;", &tool_ctx("edit", "a.ts", "k2"), &live);
        let d = m.ast_condition_diagnostics();
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].rule_name.as_str(), d[0].lang.as_str()), ("bad", "ts"));
        assert!(!d[0].parse_errors.is_empty() && d[0].parse_errors.iter().all(|e| e != SOURCE_SYNTAX_PARSE_ERROR));
        // 소스 쪽 구문 오류만 있으면 진단이 아니다.
        let mut ok = TtsrManager::new(TtsrSettings::default());
        ok.add_rule(&ast_rule("fine", "foo($A)"));
        ok.check_ast_snapshot("foo(1);\nlet = ;", &tool_ctx("edit", "a.ts", "k1"), &live);
        assert!(ok.ast_condition_diagnostics().is_empty());
    }

    #[test]
    fn check_snapshot_scans_full_text_without_touching_buffers_and_mark_at_sets_turn() {
        let mut m = TtsrManager::new(TtsrSettings::default());
        let mut r = rule("early", "NEEDLE");
        r.repeat_mode = Some("after-gap".into());
        r.repeat_gap = Some(5);
        m.add_rule(&r);

        // Long trailing suffix exceeds the safe regex tail window (4 * 6 = 24 chars),
        // so `check_delta` alone misses an early match if pushed in one big chunk, while
        // `check_snapshot` scans the full snapshot and does not pollute stream buffers.
        let big = format!("NEEDLE{}", "x".repeat(200));
        assert!(m.check_delta(&big, &MatchContext::text()).is_empty());
        assert_eq!(m.check_snapshot(&big, &MatchContext::text()).len(), 1);

        // `mark_injected_by_names_at` records the explicit turn count.
        m.restore_message_count(10);
        m.mark_injected_by_names_at(&["early".into()], 6);
        assert!(m.check_snapshot(&big, &MatchContext::text()).is_empty(), "gap 4 < 5");
        m.increment_message_count(); // 11 -> gap 5 >= 5
        assert_eq!(m.check_snapshot(&big, &MatchContext::text()).len(), 1);
    }
}

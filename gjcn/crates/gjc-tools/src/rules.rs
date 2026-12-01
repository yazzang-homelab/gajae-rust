//! 규칙(rule) 값과 활성 규칙 스냅샷. 원본 `capability/rule.ts`(`Rule`·`parseRuleConditionAndScope`·`getActiveRules`)와
//! `discovery/helpers.ts`의 `buildRuleFromMarkdown`.
//!
//! 규칙 발견(폴더 순회·제공자 우선순위)은 `gjc-session`의 `rules` 모듈이 맡고, 여기에는 값과 해석, 그리고 `rule://` 읽기가
//! 쓰는 프로세스 전역 스냅샷만 둔다(원본도 `setActiveRules`로 프로세스 전역에 둔다).

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use serde_json::{Map, Value};

use crate::skill::frontmatter::parse_frontmatter;

/// 규칙 하나(원본 `Rule`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Rule {
    /// 파일 이름에서 뗀 이름.
    pub name: String,
    /// 규칙 파일 절대 경로.
    pub path: String,
    /// 앞머리를 뗀 본문.
    pub content: String,
    pub globs: Option<Vec<String>>,
    pub always_apply: bool,
    pub description: Option<String>,
    /// TTSR 트리거 정규식들.
    pub condition: Option<Vec<String>>,
    /// TTSR ast-grep 패턴들.
    pub ast_condition: Option<Vec<String>>,
    /// TTSR 스트림 범위 토큰(`text`·`thinking`·`tool:edit(*.ts)`).
    pub scope: Option<Vec<String>>,
    pub interrupt_mode: Option<String>,
    pub repeat_mode: Option<String>,
    pub repeat_gap: Option<u64>,
    /// 제공자 id(`native`·`agents`…)와 범위(`user`/`project`). 원본 `_source`.
    pub provider: String,
    pub level: String,
}

/// 원본 `CONDITION_GLOB_SCOPE_TOOLS`.
const CONDITION_GLOB_SCOPE_TOOLS: [&str; 2] = ["edit", "write"];

/// 원본 `normalizeRuleField`: 문자열 하나 또는 문자열 배열을 다듬고 중복을 없앤다. 비면 `None`.
fn normalize_rule_field(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::String(s) => {
            let token = crate::hashline::js_trim(s);
            (!token.is_empty()).then(|| vec![token.to_string()])
        }
        Value::Array(items) => {
            let tokens: Vec<String> = items.iter().filter_map(Value::as_str).map(|s| crate::hashline::js_trim(s).to_string()).filter(|s| !s.is_empty()).collect();
            if tokens.is_empty() { None } else { Some(dedupe(tokens)) }
        }
        _ => None,
    }
}

fn dedupe(tokens: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    tokens.into_iter().filter(|t| seen.insert(t.clone())).collect()
}

/// 원본 `splitScopeTokens`: 괄호·따옴표 밖의 쉼표로만 나눈다.
fn split_scope_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let (mut paren, mut bracket, mut brace) = (0usize, 0usize, 0usize);
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    for c in value.chars() {
        if let Some(q) = quote {
            current.push(c);
            if c == q && prev != Some('\\') {
                quote = None;
            }
            prev = Some(c);
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '{' => brace += 1,
            '}' => brace = brace.saturating_sub(1),
            ',' if paren == 0 && bracket == 0 && brace == 0 => {
                let token = crate::hashline::js_trim(&current);
                if !token.is_empty() {
                    tokens.push(token.to_string());
                }
                current.clear();
                prev = Some(c);
                continue;
            }
            _ => {}
        }
        current.push(c);
        prev = Some(c);
    }
    let tail = crate::hashline::js_trim(&current);
    if !tail.is_empty() {
        tokens.push(tail.to_string());
    }
    tokens
}

/// 원본 `normalizeScopeField`.
fn normalize_scope_field(value: Option<&Value>) -> Option<Vec<String>> {
    let normalized = normalize_rule_field(value)?;
    let tokens: Vec<String> = normalized.iter().flat_map(|t| split_scope_tokens(t)).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() { None } else { Some(dedupe(tokens)) }
}

/// 원본 `isLikelyFileGlob`: `*.rs`처럼 파일 글롭으로 보이는 조건 약식.
fn is_likely_file_glob(value: &str) -> bool {
    let token = crate::hashline::js_trim(value);
    if token.is_empty() || token.contains(['\\', '^', '$', '+', '|', '(', ')']) || !token.contains(['?', '*', '[', ']', '{', '}']) {
        return false;
    }
    if token.contains('/') {
        return true;
    }
    // `/^\*\.[^\s/]+$/`
    token.strip_prefix("*.").is_some_and(|rest| !rest.is_empty() && !rest.chars().any(|c| c.is_whitespace() || c == '/'))
}

/// `(condition, astCondition, scope)`.
pub type ConditionAndScope = (Option<Vec<String>>, Option<Vec<String>>, Option<Vec<String>>);

/// 원본 `parseRuleConditionAndScope`: `(condition, astCondition, scope)`.
/// 옛 키 `ttsr_trigger`/`ttsrTrigger`는 `condition`의 대체값이고, 글롭처럼 보이는 조건은 `tool:edit(글롭)`·`tool:write(글롭)` 범위와
/// 전부 맞는 조건 `.*`로 바뀐다.
pub fn parse_rule_condition_and_scope(fm: &Map<String, Value>) -> ConditionAndScope {
    // JS `??`: null·없음만 건너뛴다.
    let raw_condition = [fm.get("condition"), fm.get("ttsr_trigger"), fm.get("ttsrTrigger")].into_iter().flatten().find(|v| !v.is_null());
    let parsed_condition = normalize_rule_field(raw_condition);
    let parsed_ast = normalize_rule_field(fm.get("astCondition"));
    let parsed_scope = normalize_scope_field(fm.get("scope"));
    let mut inferred_scope = Vec::new();
    let mut condition = Vec::new();
    for token in parsed_condition.unwrap_or_default() {
        if is_likely_file_glob(&token) {
            for tool in CONDITION_GLOB_SCOPE_TOOLS {
                inferred_scope.push(format!("tool:{tool}({token})"));
            }
            continue;
        }
        condition.push(token);
    }
    if condition.is_empty() && !inferred_scope.is_empty() {
        condition.push(".*".to_string());
    }
    let mut scope = parsed_scope.unwrap_or_default();
    scope.extend(inferred_scope);
    let none_if_empty = |v: Vec<String>| (!v.is_empty()).then(|| dedupe(v));
    (none_if_empty(condition), parsed_ast.map(dedupe), none_if_empty(scope))
}

/// 원본 `buildRuleFromMarkdown`. `rule_name`이 있으면 이름으로 쓰고, 없으면 `name`에서 끝의 `.md`/`.mdc`(`strip_ext`)를 뗀다.
pub fn build_rule_from_markdown(name: &str, content: &str, file_path: &str, provider: &str, level: &str, rule_name: Option<&str>, strip_ext: &[&str]) -> Rule {
    let parsed = parse_frontmatter(content);
    let fm = &parsed.frontmatter;
    let (condition, ast_condition, scope) = parse_rule_condition_and_scope(fm);
    let globs = match fm.get("globs") {
        Some(Value::Array(a)) => Some(a.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        Some(Value::String(s)) => Some(vec![s.clone()]),
        _ => None,
    };
    let resolved_name = match rule_name {
        Some(n) => n.to_string(),
        None => strip_ext.iter().find_map(|ext| name.strip_suffix(*ext)).unwrap_or(name).to_string(),
    };
    let interrupt_mode = fm.get("interruptMode").and_then(Value::as_str).filter(|m| matches!(*m, "never" | "prose-only" | "tool-only" | "always")).map(str::to_string);
    let repeat_mode = fm.get("repeatMode").and_then(Value::as_str).filter(|m| matches!(*m, "once" | "after-gap")).map(str::to_string);
    let repeat_gap = fm.get("repeatGap").and_then(Value::as_f64).filter(|g| g.fract() == 0.0 && *g > 0.0 && *g < 9e15).map(|g| g as u64);
    Rule {
        name: resolved_name,
        path: file_path.to_string(),
        content: parsed.body,
        globs,
        always_apply: fm.get("alwaysApply") == Some(&Value::Bool(true)),
        description: fm.get("description").and_then(Value::as_str).map(str::to_string),
        condition,
        ast_condition,
        scope,
        interrupt_mode,
        repeat_mode,
        repeat_gap,
        provider: provider.to_string(),
        level: level.to_string(),
    }
}

static ACTIVE_RULES: Mutex<Vec<Rule>> = Mutex::new(Vec::new());

/// 활성 규칙 스냅샷(`rule://`이 읽는다). 원본 `getActiveRules`.
pub fn active_rules() -> Vec<Rule> {
    ACTIVE_RULES.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// 활성 규칙 스냅샷을 바꾼다. 최상위 세션이 시작 때 한 번 부른다(원본 `setActiveRules`).
pub fn set_active_rules(rules: Vec<Rule>) {
    *ACTIVE_RULES.lock().unwrap_or_else(PoisonError::into_inner) = rules;
}

/// `rule://<이름>` 해석(원본 `RuleProtocolHandler.resolve`): `(본문, 규칙 파일 경로)`.
pub fn resolve_rule_url(url: &str) -> Result<(String, String), String> {
    let rest = url.get("rule://".len()..).unwrap_or("");
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    // 원본 `rawHost`: 퍼센트 디코딩에 실패하면 그대로 둔다.
    let name = percent_decode(authority).unwrap_or_else(|| authority.to_string());
    if name.is_empty() {
        return Err("rule:// URL requires a rule name: rule://<name>".to_string());
    }
    let rules = active_rules();
    match rules.iter().find(|r| r.name == name) {
        Some(rule) => Ok((rule.content.clone(), rule.path.clone())),
        None => {
            let available = rules.iter().map(|r| r.name.as_str()).collect::<Vec<_>>();
            let list = if available.is_empty() { "none".to_string() } else { available.join(", ") };
            Err(format!("Unknown rule: {name}\nAvailable: {list}"))
        }
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(content: &str) -> Rule {
        build_rule_from_markdown("a.md", content, "/p/a.md", "native", "project", None, &[".md", ".mdc"])
    }

    #[test]
    fn 앞머리의_필드를_규칙으로_옮긴다() {
        let r = rule("---\ndescription: 설명\nalwaysApply: true\nglobs: [\"*.rs\", 1]\n---\n본문\n");
        assert_eq!((r.name.as_str(), r.content.as_str()), ("a", "본문"));
        assert_eq!(r.description.as_deref(), Some("설명"));
        assert!(r.always_apply);
        assert_eq!(r.globs, Some(vec!["*.rs".to_string()]));
    }

    #[test]
    fn always_apply는_불리언_참일_때만_켜진다() {
        assert!(!rule("---\nalwaysApply: \"true\"\n---\nx").always_apply);
        assert!(!rule("---\nalwaysApply: 1\n---\nx").always_apply);
        assert!(rule("---\nalwaysApply: true\n---\nx").always_apply);
    }

    #[test]
    fn 글롭_조건은_범위로_바뀌고_조건은_점별표가_된다() {
        let (cond, ast, scope) = parse_rule_condition_and_scope(&parse_frontmatter("---\ncondition: \"*.rs\"\nscope: text\n---\n").frontmatter);
        assert_eq!(cond, Some(vec![".*".to_string()]));
        assert_eq!(ast, None);
        assert_eq!(scope, Some(vec!["text".into(), "tool:edit(*.rs)".into(), "tool:write(*.rs)".into()]));
    }

    #[test]
    fn 옛_키와_범위_쉼표_분리() {
        let fm = parse_frontmatter("---\nttsr_trigger: [\"foo\", \"foo\", \" \"]\nscope: \"text, tool:edit(*.{ts,tsx})\"\n---\n").frontmatter;
        let (cond, _, scope) = parse_rule_condition_and_scope(&fm);
        assert_eq!(cond, Some(vec!["foo".to_string()]));
        assert_eq!(scope, Some(vec!["text".into(), "tool:edit(*.{ts,tsx})".into()]));
    }

    #[test]
    fn 반복_필드는_검증된_값만_받는다() {
        let r = rule("---\ninterruptMode: sometimes\nrepeatMode: after-gap\nrepeatGap: 0\n---\nx");
        assert_eq!((r.interrupt_mode, r.repeat_mode.as_deref(), r.repeat_gap), (None, Some("after-gap"), None));
        assert_eq!(rule("---\nrepeatGap: 3\n---\nx").repeat_gap, Some(3));
    }

    #[test]
    fn 확장자_뗌은_끝의_한_번만() {
        let r = build_rule_from_markdown("a.md.md", "x", "/p", "native", "user", None, &[".md", ".mdc"]);
        assert_eq!(r.name, "a.md");
    }

    #[test]
    fn rule_주소_해석() {
        set_active_rules(vec![Rule { name: "한글".into(), path: "/p/한글.md".into(), content: "본문".into(), ..Rule::default() }]);
        assert_eq!(resolve_rule_url("rule://%ED%95%9C%EA%B8%80").unwrap(), ("본문".to_string(), "/p/한글.md".to_string()));
        assert_eq!(resolve_rule_url("rule://x").unwrap_err(), "Unknown rule: x\nAvailable: 한글");
        assert_eq!(resolve_rule_url("rule://").unwrap_err(), "rule:// URL requires a rule name: rule://<name>");
        set_active_rules(Vec::new());
        assert_eq!(resolve_rule_url("rule://x").unwrap_err(), "Unknown rule: x\nAvailable: none");
    }
}

//! 번들 역할 에이전트(executor·planner·architect·critic). 원본 `task/agents.ts`의 `buildAgentContent`와
//! `discovery/helpers.ts`의 `parseAgentFields`를 따른다. 프론트매터는 이 네 파일이 쓰는 키만 읽는다.

use gjc_session::template;
use serde_json::json;

const EXECUTOR: &str = include_str!("../../prompts/agents/executor.md");
const PLANNER: &str = include_str!("../../prompts/agents/planner.md");
const ARCHITECT: &str = include_str!("../../prompts/agents/architect.md");
const CRITIC: &str = include_str!("../../prompts/agents/critic.md");
const RESTRICTED_BASH: &str = include_str!("../../prompts/agents/restricted-bash.md");
const RALPLAN_PERSISTENCE: &str = include_str!("../../prompts/agents/ralplan-persistence.md");

/// 번들 에이전트 한 개.
#[derive(Debug, Clone)]
pub struct AgentDef {
    pub name: String,
    pub description: String,
    /// 프론트매터 `tools`(소문자, `yield`가 없으면 뒤에 붙인다). 없으면 기본 도구 전체.
    pub tools: Option<Vec<String>>,
    pub thinking_level: Option<String>,
    /// 프론트매터 `model`(쉼표로 이은 선택자 사슬). 번들 네 역할은 두지 않는다(원본 `AgentDefinition.model`).
    pub model: Vec<String>,
    pub blocking: bool,
    pub fork_context: Option<String>,
    /// 프론트매터 `bashAllowedPrefixes`: 제한 자식 세션의 bash 허용 접두(trim·비공백만). 원본 `parseAgentFields`.
    pub bash_allowed_prefixes: Vec<String>,
    /// 본문 템플릿(`{{#if ultragoalRedTeam}}`는 실행 때 푼다).
    body: String,
}

fn csv(value: &str) -> Vec<String> {
    value.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// YAML 목록·흐름 목록 항목의 인용을 벗긴다(원본 YAML 파서가 인용을 풀어 주는 것과 같다).
fn unquote(item: &str) -> String {
    let item = item.trim();
    let unquoted = item.strip_prefix('"').and_then(|s| s.strip_suffix('"')).or_else(|| item.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')));
    unquoted.unwrap_or(item).to_string()
}

fn parse(source: &str) -> AgentDef {
    let rest = source.strip_prefix("---\n").unwrap_or(source);
    let (front, body) = rest.split_once("\n---\n").unwrap_or(("", rest));
    let mut def = AgentDef { name: String::new(), description: String::new(), tools: None, thinking_level: None, model: Vec::new(), blocking: false, fork_context: None, bash_allowed_prefixes: Vec::new(), body: body.to_string() };
    // `bashAllowedPrefixes:` 아래 들여쓴 `  - …` 목록 줄을 읽는다(다른 키가 나오면 끝).
    let mut prefix_list = false;
    for line in front.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if prefix_list && let Some(item) = line.trim().strip_prefix('-') {
                let item = unquote(item);
                if !item.is_empty() {
                    def.bash_allowed_prefixes.push(item);
                }
            }
            continue;
        }
        prefix_list = false;
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match key {
            "name" => def.name = value.to_string(),
            "description" => def.description = value.to_string(),
            "tools" => def.tools = Some(csv(&value.to_ascii_lowercase())),
            "thinking-level" => def.thinking_level = Some(value.to_string()),
            "model" => def.model = csv(value),
            "blocking" => def.blocking = value == "true",
            "forkContext" => def.fork_context = Some(value.to_string()),
            "bashAllowedPrefixes" => {
                if value.is_empty() {
                    prefix_list = true;
                } else {
                    // 한 줄 형태: YAML 흐름 목록 `["a", "b"]` 또는 CSV(원본 `parseArrayOrCSV`).
                    let inner = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap_or(value);
                    def.bash_allowed_prefixes = inner.split(',').map(unquote).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                }
            }
            _ => {}
        }
    }
    // 원본 `parseAgentFields`: `.map(trim).filter(Boolean)`.
    def.bash_allowed_prefixes = def.bash_allowed_prefixes.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    // 도구 목록을 명시한 하위 에이전트는 늘 `yield`가 필요하다(원본 `parseAgentFields`).
    if let Some(tools) = def.tools.as_mut()
        && !tools.iter().any(|t| t == "yield")
    {
        tools.push("yield".into());
    }
    def
}

/// 번들 역할 이름 순서(원본 `EMBEDDED_AGENT_DEFS`).
pub fn bundled() -> Vec<AgentDef> {
    [EXECUTOR, ARCHITECT, PLANNER, CRITIC].into_iter().map(parse).collect()
}

pub fn find(name: &str) -> Option<AgentDef> {
    bundled().into_iter().find(|a| a.name == name)
}

impl AgentDef {
    /// 시스템 프롬프트 `[ROLE]` 칸에 들어갈 본문(원본 `buildAgentContent` → `prompt.render(agent.systemPrompt, …)` → `containSubagentRoleBody`).
    pub fn role_body(&self, ultragoal_red_team: bool) -> String {
        let fragment = |t: &str, ctx: serde_json::Value| template::render(t, &ctx).unwrap_or_default();
        let restricted = fragment(RESTRICTED_BASH, json!({}));
        let persistence = fragment(RALPLAN_PERSISTENCE, json!({"stage": self.name}));
        let rendered = template::render(&self.body, &json!({"restrictedBash": restricted, "ralplanPersistence": persistence, "ultragoalRedTeam": ultragoal_red_team})).unwrap_or_default();
        contain_role_body(&rendered)
    }
}

/// 호스트 틀 태그(`[ROLE]`·`[CONTEXT]`·`[COOP]`·`[COMPLETION]`)가 본문에 글자 그대로 있으면 전각 괄호로 바꾼다(원본 `containSubagentRoleBody`).
pub fn contain_role_body(body: &str) -> String {
    let chars: Vec<char> = body.chars().collect();
    let is_gap = |c: char| {
        matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{1680}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
            || ('\u{2000}'..='\u{200a}').contains(&c)
    };
    let tag_end = |start: usize| -> Option<usize> {
        let mut i = start + 1;
        while i < chars.len() && is_gap(chars[i]) {
            i += 1;
        }
        if chars.get(i) == Some(&'/') {
            i += 1;
            while i < chars.len() && is_gap(chars[i]) {
                i += 1;
            }
        }
        let word_len = ["completion", "context", "role", "coop"].iter().find_map(|w| {
            let slice: String = chars[i..(i + 10).min(chars.len())].iter().collect::<String>().to_lowercase();
            if !slice.starts_with(w) {
                return None;
            }
            let after = chars.get(i + w.len());
            (after.is_none() || after.is_some_and(|c| is_gap(*c) || *c == ']')).then_some(w.len())
        })?;
        i += word_len;
        while i < chars.len() && is_gap(chars[i]) {
            i += 1;
        }
        (chars.get(i) == Some(&']')).then_some(i + 1)
    };
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' && let Some(end) = tag_end(i) {
            out.extend(chars[i..end].iter().map(|c| match c {
                '[' => '［',
                ']' => '］',
                c => *c,
            }));
            i = end;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 번들_네_역할의_프론트매터를_읽는다() {
        let names: Vec<String> = bundled().into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["executor", "architect", "planner", "critic"]);
        let planner = find("planner").unwrap();
        assert_eq!(planner.tools.as_deref(), Some(&["read", "search", "find", "lsp", "ast_grep", "web_search", "bash", "irc", "yield"].map(String::from)[..]));
        assert_eq!(planner.thinking_level.as_deref(), Some("medium"));
        assert!(find("architect").unwrap().blocking);
        assert!(find("executor").unwrap().tools.is_none());
        // 번들 planner·architect·critic은 bash 허용 접두를 가진다(executor는 없다).
        assert_eq!(
            planner.bash_allowed_prefixes,
            ["gjc ralplan --write", "gjc state", "git status", "git log", "git show", "git diff", "git blame", "git rev-parse", "git ls-files"].map(String::from)
        );
        assert!(find("executor").unwrap().bash_allowed_prefixes.is_empty());
    }

    #[test]
    fn 본문에_틀_태그가_있으면_전각_괄호로_바꾼다() {
        assert_eq!(contain_role_body("a [ROLE] b [/ coop ] c [x]"), "a ［ROLE］ b ［/ coop ］ c [x]");
    }

    #[test]
    fn 실행자_본문은_레드팀_조각을_뺀다() {
        let body = find("executor").unwrap().role_body(false);
        assert!(body.starts_with("<identity>\nYou are Executor."), "{body}");
        assert!(!body.contains("{{"), "템플릿 표지가 남으면 안 됩니다");
    }
}

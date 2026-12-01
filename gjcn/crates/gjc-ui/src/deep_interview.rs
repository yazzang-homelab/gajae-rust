//! 심화 면접(deep-interview) 질문 본문의 해석(원본 `deep-interview/render-middleware.ts`의 `parseRoundQuestion`·`parseTopologyQuestion`·
//! `isDeepInterviewAskQuestion`·`formatDeepInterviewSelectorPrompt`·`renderDeepInterviewAskQuestion`, `gjc-runtime/workflow-placeholder.ts`의 자리표시 판정).
//! 선택창 제목을 짧은 글로 바꾸고, 선택지에 번호를 붙일지 정하고, 대화 기록의 `ask` 호출·결과 렌더에서 질문을 구획으로 그리는 데 쓴다.
//! 이식하지 않은 것: 어시스턴트 글 렌더(`renderDeepInterviewAssistantText`)의 progress·threshold 모델(`ask` 질문에는 쓰이지 않는다).

use std::rc::Rc;

use gjc_tui::component::{Container, component_ref};
use gjc_tui::components::{DefaultTextStyle, Markdown, Spacer, Text};
use regex::Regex;

use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_tui::get_markdown_theme;

const PLACEHOLDER_TOKENS: [&str; 10] = ["empty", "n/a", "n-a", "na", "none", "placeholder", "stub", "tbd", "todo", "unused"];

/// 원본 `isWorkflowPlaceholderText`: 비었거나 자리표시 낱말 하나뿐인 글.
pub fn is_workflow_placeholder(value: &str) -> bool {
    let normalized = value.trim().to_lowercase();
    normalized.is_empty() || PLACEHOLDER_TOKENS.contains(&normalized.as_str())
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("고정 정규식")
}

enum Model {
    Round { round: String, component: Option<String>, targeting: Option<String>, mode: Option<String>, why_now: Option<String>, ambiguity: Option<String>, question: String },
    Topology { context: Option<String>, components: Vec<(String, String)>, question: String },
}

fn normalize(text: &str) -> String {
    text.trim().replace("\r\n", "\n")
}

fn parse_round(text: &str) -> Option<Model> {
    let normalized = normalize(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let header_re = re(r"(?i)^Round\s+\d+\s+\|");
    let header_index = lines.iter().position(|l| header_re.is_match(l.trim()))?;
    let header = lines[header_index].trim();
    let body = lines[header_index + 1..].join("\n").trim().to_string();
    if is_workflow_placeholder(&body) {
        return None;
    }
    let cap = |m: Option<regex::Match<'_>>| m.map(|m| m.as_str().trim().to_string());
    if let Some(c) = re(r"(?i)^Round\s+(\d+)\s+\|\s+Component:\s*(.*?)\s+\|\s+Targeting:\s*(.*?)\s+\|\s+Why now:\s*(.*?)\s+\|\s+Ambiguity:\s*(.+?)%?\s*$").captures(header) {
        return Some(Model::Round { round: c[1].to_string(), component: cap(c.get(2)), targeting: cap(c.get(3)), mode: None, why_now: cap(c.get(4)), ambiguity: cap(c.get(5)), question: body });
    }
    if let Some(c) = re(r"(?i)^Round\s+(\d+)\s+\|\s+Targeting:\s*(.*?)\s+\|\s+Why now:\s*(.*?)\s+\|\s+Ambiguity:\s*(.+?)%?\s*$").captures(header) {
        return Some(Model::Round { round: c[1].to_string(), component: None, targeting: cap(c.get(2)), mode: None, why_now: cap(c.get(3)), ambiguity: cap(c.get(4)), question: body });
    }
    if let Some(c) = re(r"(?i)^Round\s+(\d+)\s+\|\s+(.*?)\s+\|\s+Ambiguity:\s*(.+?)%?\s*$").captures(header) {
        return Some(Model::Round { round: c[1].to_string(), component: None, targeting: None, mode: cap(c.get(2)), why_now: None, ambiguity: cap(c.get(3)), question: body });
    }
    None
}

fn parse_topology(text: &str) -> Option<Model> {
    let normalized = normalize(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let header_re = re(r"(?i)^Round\s+0\s+\|\s+Topology confirmation\s+\|\s+Ambiguity:\s+not scored yet");
    let header_index = lines.iter().position(|l| header_re.is_match(l.trim()))?;
    let component_re = re(r"^\s*\d+\.\s+([^:]+):\s+(.+)$");
    let mut components = Vec::new();
    let mut context_lines: Vec<&str> = Vec::new();
    let mut question_lines: Vec<&str> = Vec::new();
    let mut in_question = false;
    for line in &lines[header_index + 1..] {
        let trimmed = line.trim();
        if let Some(c) = component_re.captures(line) {
            components.push((c[1].trim().to_string(), c[2].trim().to_string()));
            continue;
        }
        if trimmed.ends_with('?') {
            in_question = true;
        }
        if trimmed.is_empty() {
            continue;
        }
        if in_question {
            question_lines.push(trimmed);
        } else {
            context_lines.push(trimmed);
        }
    }
    let question = question_lines.join("\n");
    if is_workflow_placeholder(&question) {
        return None;
    }
    let context = context_lines.join("\n");
    Some(Model::Topology { context: (!context.is_empty()).then_some(context), components, question })
}

/// 원본 `formatNumberedOptionLabel`.
pub fn format_numbered_option_label(label: &str, index: usize) -> String {
    let already = label.trim_start().split_once(['.', ')']).is_some_and(|(digits, rest)| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && rest.starts_with(char::is_whitespace));
    if already { label.to_string() } else { format!("{}. {label}", index + 1) }
}

fn parse_question(text: &str) -> Option<Model> {
    parse_topology(text).or_else(|| parse_round(text))
}

/// 원본 `addLabel`: 빈 줄 + 굵은 강조색 이름 + 값(마크다운, 도구 출력색).
fn add_label(container: &mut Container, label: &str, value: Option<&str>, theme: &Rc<Theme>) {
    let Some(value) = value.filter(|v| !v.is_empty()) else { return };
    container.add_child(component_ref(Spacer::new(1)));
    container.add_child(component_ref(Text::new(theme.fg(ThemeColor::Accent, &theme.bold(label)), 0, 0, None)));
    let t = theme.clone();
    let style = DefaultTextStyle { color: Some(Rc::new(move |v| t.fg(ThemeColor::ToolOutput, v))), ..Default::default() };
    container.add_child(component_ref(Markdown::new(value, 2, 0, get_markdown_theme(), Some(style), 2)));
}

/// 원본 `renderDeepInterviewAskQuestion`: 해석되는 심화 면접 질문이면 구획 렌더, 아니면 `None`.
pub fn render_ask_question(question: &str, theme: &Rc<Theme>) -> Option<Container> {
    let model = parse_question(question)?;
    let mut container = Container::new();
    let title = |text: &str| component_ref(Text::new(theme.fg(ThemeColor::ToolTitle, &theme.bold(text)), 0, 0, None));
    match model {
        Model::Round { round, component, targeting, mode, why_now, ambiguity, question } => {
            let mut meta = vec![format!("Round {round}")];
            if let Some(a) = ambiguity.as_deref().filter(|a| !a.is_empty()) {
                meta.push(format!("Ambiguity {}%", a.strip_suffix('%').unwrap_or(a)));
            }
            container.add_child(title(&format!("Deep Interview · {}", meta.join(" · "))));
            add_label(&mut container, "Component", component.as_deref(), theme);
            add_label(&mut container, "Mode", mode.as_deref(), theme);
            add_label(&mut container, "Target", targeting.as_deref(), theme);
            add_label(&mut container, "Why now", why_now.as_deref(), theme);
            add_label(&mut container, "Question", Some(&question), theme);
        }
        Model::Topology { context, components, question } => {
            container.add_child(title("Deep Interview · Round 0 · Topology confirmation"));
            add_label(&mut container, "Ambiguity", Some("Not scored yet"), theme);
            add_label(&mut container, "Reading", context.as_deref(), theme);
            if !components.is_empty() {
                let joined = components.iter().enumerate().map(|(i, (name, description))| format!("{}. **{name}**\n   {description}", i + 1)).collect::<Vec<_>>().join("\n\n");
                add_label(&mut container, "Components", Some(&joined), theme);
            }
            add_label(&mut container, "Question", Some(&question), theme);
        }
    }
    Some(container)
}

/// 원본 `isLegacyDeepInterviewPlaceholder`: 머리글만 있고 본문이 자리표시인 옛 형식.
pub fn is_legacy_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    let lines: Vec<&str> = trimmed.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let header_re = re(r"(?i)^Round\s+\d+\s+\|.*\bAmbiguity\b");
    let Some(at) = lines.iter().position(|l| header_re.is_match(l.trim())) else { return false };
    is_workflow_placeholder(&lines[at + 1..].join("\n"))
}

/// 원본 `isDeepInterviewAskQuestion`.
pub fn is_deep_ask_question(question: &str) -> bool {
    if parse_question(question).is_some() {
        return true;
    }
    let normalized = normalize(question);
    if is_legacy_placeholder(&normalized) {
        return false;
    }
    re(r"(?i)(?:^|\n)\s*Round\s+\d+\s*\|.*?\bAmbiguity\b").is_match(&normalized)
}

/// 원본 `formatDeepInterviewSelectorPrompt`: 선택창 제목으로 쓸 글(해석되지 않으면 `None`).
pub fn format_selector_prompt(question: &str) -> Option<String> {
    let model = parse_question(question)?;
    Some(match model {
        Model::Topology { context, components, question } => {
            let mut parts: Vec<String> = vec!["Deep Interview · Round 0 · Topology confirmation".into(), "Ambiguity: not scored yet".into()];
            if let Some(context) = context {
                parts.push(format!("Reading:\n{context}"));
            }
            if !components.is_empty() {
                parts.push("Components:".into());
                parts.extend(components.iter().enumerate().map(|(i, (name, description))| format!("{}. {name} — {description}", i + 1)));
            }
            if !question.is_empty() {
                parts.push(format!("Question:\n{question}"));
            }
            parts.join("\n\n")
        }
        Model::Round { round, component, targeting, mode, why_now, ambiguity, question } => {
            let mut parts: Vec<String> = vec![match ambiguity {
                Some(a) => format!("Deep Interview · Round {round} · Ambiguity {}%", a.strip_suffix('%').unwrap_or(&a)),
                None => format!("Deep Interview · Round {round}"),
            }];
            parts.extend(component.filter(|v| !v.is_empty()).map(|v| format!("Component: {v}")));
            parts.extend(mode.filter(|v| !v.is_empty()).map(|v| format!("Mode: {v}")));
            parts.extend(targeting.filter(|v| !v.is_empty()).map(|v| format!("Target: {v}")));
            parts.extend(why_now.filter(|v| !v.is_empty()).map(|v| format!("Why now: {v}")));
            if !question.is_empty() {
                parts.push(question);
            }
            parts.join("\n")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 라운드_질문은_짧은_제목으로_바뀐다() {
        let q = "Round 2 | Targeting: auth | Why now: gap | Ambiguity: 35%\nWhich login?";
        assert_eq!(format_selector_prompt(q).as_deref(), Some("Deep Interview · Round 2 · Ambiguity 35%\nTarget: auth\nWhy now: gap\nWhich login?"));
        assert!(is_deep_ask_question(q));
    }

    #[test]
    fn 위상_질문은_구성요소를_나열한다() {
        let q = "Round 0 | Topology confirmation | Ambiguity: not scored yet\nA repo.\n1. api: serves\n2. ui: shows\nIs this right?";
        assert_eq!(
            format_selector_prompt(q).as_deref(),
            Some("Deep Interview · Round 0 · Topology confirmation\n\nAmbiguity: not scored yet\n\nReading:\nA repo.\n\nComponents:\n\n1. api — serves\n\n2. ui — shows\n\nQuestion:\nIs this right?")
        );
    }

    #[test]
    fn 일반_질문과_자리표시_본문은_해당하지_않는다() {
        assert!(!is_deep_ask_question("Which color?"));
        assert!(format_selector_prompt("Which color?").is_none());
        assert!(!is_deep_ask_question("Round 1 | Targeting: a | Why now: b | Ambiguity: 10%\nTODO"));
    }

    #[test]
    fn 머리글만_닮은_글은_번호를_붙이되_제목은_바꾸지_않는다() {
        let q = "Round 3 | whatever Ambiguity high\nbody";
        assert!(is_deep_ask_question(q));
    }
}

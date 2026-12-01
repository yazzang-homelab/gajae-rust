//! 대화형 스킬 명령 `/skill:<이름> [인자]`(원본 `extensibility/skills.ts`의 `resolveSkillSlashCommands`·`parseSkillInvocations`,
//! `input-controller.ts`의 `#invokeSkillCommand`).
//!
//! 원본과 다른 점: 앞머리 `hide: true` 스킬을 빼는 갈래와 하위 스킬 활성(`gjc-plugins`)은 없다(이 구현의 스킬 발견에 그 필드·플러그인이 없다).

use std::sync::LazyLock;

use gjc_tools::skill::discovery::LoadedSkill;
use regex::Regex;

/// 자동완성에서 위로 올리는 번들 GJC 스킬(원본 `DEFAULT_GJC_DEFINITION_NAMES`, 우선순위 100).
const DEFAULT_GJC_NAMES: [&str; 4] = ["autoresearch", "deep-interview", "ralplan", "ultragoal"];

/// 명령 이름(`skill:<이름>`)과 스킬.
pub struct SkillCommand {
    pub name: String,
    pub skill: LoadedSkill,
}

impl SkillCommand {
    pub fn priority(&self) -> Option<f64> {
        DEFAULT_GJC_NAMES.contains(&self.skill.name.as_str()).then_some(100.0)
    }
}

/// 원본 `#rebuildSkillSlashCommands`: `skills.enableSkillCommands`가 꺼져 있으면 없다. 같은 이름(대소문자 무시)은 먼저 든 쪽만.
pub fn resolve(skills: Vec<LoadedSkill>, enabled: bool) -> Vec<SkillCommand> {
    if !enabled {
        return Vec::new();
    }
    let mut claimed = std::collections::HashSet::new();
    skills
        .into_iter()
        .filter_map(|skill| {
            let name = format!("skill:{}", skill.name);
            claimed.insert(name.to_lowercase()).then_some(SkillCommand { name, skill })
        })
        .collect()
}

/// 한 번의 스킬 호출.
pub struct Invocation<'a> {
    pub args: String,
    pub skill: &'a LoadedSkill,
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(^|\s)/(skill:\S+)").expect("regex"));
static MULTI_BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").expect("regex"));
static TRAILING_BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+\n").expect("regex"));
static LEADING_BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]+").expect("regex"));

/// 원본 `parseSkillInvocations`: 글 속의 알려진 `/skill:<이름>`을 모두 찾는다. 첫 토큰이 글머리면 각 호출의 인자는 다음 토큰까지,
/// 아니면(문장 속 호출) 토큰을 뺀 글 전체가 모든 호출의 인자다. 글이 `/`로 시작하는데 첫 토큰이 모르는 것이면 호출이 아니다.
pub fn parse<'a>(text: &str, commands: &'a [SkillCommand]) -> Vec<Invocation<'a>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let lookup = |name: &str| {
        let lower = name.to_lowercase();
        commands.iter().find(|c| c.name.to_lowercase() == lower).map(|c| &c.skill)
    };
    // (토큰 시작, 끝, 스킬)
    let mut matches: Vec<(usize, usize, &LoadedSkill)> = Vec::new();
    for caps in TOKEN.captures_iter(trimmed) {
        let name = caps.get(2).expect("group");
        let Some(skill) = lookup(name.as_str()) else { continue };
        let index = name.start() - 1;
        matches.push((index, name.end(), skill));
    }
    if matches.is_empty() {
        return Vec::new();
    }
    if matches[0].0 != 0 {
        if trimmed.starts_with('/') {
            return Vec::new();
        }
        let mut pieces = String::new();
        let mut cursor = 0;
        for (start, end, _) in &matches {
            pieces.push_str(&trimmed[cursor..*start]);
            cursor = *end;
        }
        pieces.push_str(&trimmed[cursor..]);
        let args = MULTI_BLANK.replace_all(&pieces, " ");
        let args = TRAILING_BLANK.replace_all(&args, "\n");
        let args = LEADING_BLANK.replace_all(&args, "\n").trim().to_string();
        return matches.into_iter().map(|(_, _, skill)| Invocation { args: args.clone(), skill }).collect();
    }
    let ends: Vec<usize> = matches.iter().skip(1).map(|m| m.0).chain(std::iter::once(trimmed.len())).collect();
    matches
        .into_iter()
        .zip(ends)
        .map(|((_, end, skill), next)| Invocation { args: trimmed[end..next].trim().to_string(), skill })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_tools::skill::discovery::SkillSource;

    fn cmds() -> Vec<SkillCommand> {
        let skill = |n: &str| LoadedSkill { name: n.into(), description: String::new(), file_path: format!("/s/{n}"), source: SkillSource::Bundled("") };
        resolve(vec![skill("demo"), skill("demo2"), skill("Demo")], true)
    }

    fn view(text: &str) -> Vec<(String, String)> {
        let c = cmds();
        parse(text, &c).into_iter().map(|i| (i.args, i.skill.name.clone())).collect()
    }

    fn t(args: &str, skill: &str) -> (String, String) {
        (args.into(), skill.into())
    }

    #[test]
    fn leading_chain_splits_args() {
        assert_eq!(view("/skill:demo a /skill:demo2 b"), [t("a", "demo"), t("b", "demo2")]);
        assert_eq!(view("  /SKILL:DEMO  hello  "), [t("hello", "demo")]);
    }

    #[test]
    fn inline_tokens_share_remaining_text() {
        assert_eq!(view("please  /skill:demo now\n  ok"), [t("please now\nok", "demo")]);
    }

    #[test]
    fn unknown_leading_command_is_plain_text() {
        assert!(view("/skill:nope /skill:demo x").is_empty());
        assert!(view("/skill:nope x").is_empty());
        assert!(view("no tokens").is_empty());
        // 같은 이름(대소문자 무시)은 하나만 명령이 된다.
        assert_eq!(cmds().len(), 2);
    }

    #[test]
    fn disabled_setting_drops_commands() {
        assert!(resolve(vec![LoadedSkill { name: "x".into(), description: String::new(), file_path: String::new(), source: SkillSource::Bundled("") }], false).is_empty());
    }
}

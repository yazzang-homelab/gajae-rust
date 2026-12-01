//! 번들 GJC 워크플로 스킬 카탈로그. 원본 `defaults/gjc-skills.generated.ts`의 `BUNDLED_GJC_SKILL_CATALOG`와
//! 그 본문(`defaults/gjc/skills/**`)을 바이트 그대로 가져왔다(`skill/bundled/` 아래).
//!
//! 카탈로그 순서는 원본과 같다(deep-interview, ralplan, autoresearch, ultragoal). 목록 출력 순서는 발견 쪽의 정렬이 정한다.

/// 번들 스킬 한 항목(`kind: "skill"`).
pub struct BundledSkill {
    pub name: &'static str,
    pub description: &'static str,
    /// `embedded:gjc/` 뒤에 붙는 상대 경로.
    pub relative_path: &'static str,
    /// SKILL.md 전체 원문(앞머리 포함).
    pub content: &'static str,
}

/// 번들 스킬 조각(`kind: "skill-fragment"`).
pub struct BundledFragment {
    pub parent: &'static str,
    pub relative_path: &'static str,
    pub content: &'static str,
}

pub const SKILLS: [BundledSkill; 4] = [
    BundledSkill {
        name: "deep-interview",
        description: "Socratic deep interview with mathematical ambiguity gating before explicit execution approval",
        relative_path: "skills/deep-interview/SKILL.md",
        content: include_str!("bundled/deep-interview/SKILL.md"),
    },
    BundledSkill {
        name: "ralplan",
        description: "Consensus planning entrypoint that auto-gates vague ultragoal requests before execution",
        relative_path: "skills/ralplan/SKILL.md",
        content: include_str!("bundled/ralplan/SKILL.md"),
    },
    BundledSkill {
        name: "autoresearch",
        description: "Goal-directed research missions interleaving web and data evidence into a structured verdict",
        relative_path: "skills/autoresearch/SKILL.md",
        content: include_str!("bundled/autoresearch/SKILL.md"),
    },
    BundledSkill {
        name: "ultragoal",
        description: "Create and execute durable repo-native multi-goal plans over GJC goal mode artifacts.",
        relative_path: "skills/ultragoal/SKILL.md",
        content: include_str!("bundled/ultragoal/SKILL.md"),
    },
];

pub const FRAGMENTS: [BundledFragment; 9] = [
    BundledFragment { parent: "deep-interview", relative_path: "skill-fragments/deep-interview/auto-answer-uncertain.md", content: include_str!("bundled/deep-interview/auto-answer-uncertain.md") },
    BundledFragment { parent: "deep-interview", relative_path: "skill-fragments/deep-interview/lateral-review-panel.md", content: include_str!("bundled/deep-interview/lateral-review-panel.md") },
    BundledFragment { parent: "ultragoal", relative_path: "skill-fragments/ultragoal/ai-slop-cleaner.md", content: include_str!("bundled/ultragoal/ai-slop-cleaner.md") },
    BundledFragment { parent: "ultragoal", relative_path: "skill-fragments/ultragoal/validation-batch-contracts.md", content: include_str!("bundled/ultragoal/validation-batch-contracts.md") },
    BundledFragment { parent: "ultragoal", relative_path: "skill-fragments/ultragoal/boundary-cohort-gate.md", content: include_str!("bundled/ultragoal/boundary-cohort-gate.md") },
    BundledFragment { parent: "ultragoal", relative_path: "skill-fragments/ultragoal/terminal-critic-gate.md", content: include_str!("bundled/ultragoal/terminal-critic-gate.md") },
    BundledFragment { parent: "ultragoal", relative_path: "skill-fragments/ultragoal/cross-repository-succession.md", content: include_str!("bundled/ultragoal/cross-repository-succession.md") },
    BundledFragment { parent: "autoresearch", relative_path: "skill-fragments/autoresearch/auto-iterate.md", content: include_str!("bundled/autoresearch/auto-iterate.md") },
    BundledFragment { parent: "autoresearch", relative_path: "skill-fragments/autoresearch/auto-critic.md", content: include_str!("bundled/autoresearch/auto-critic.md") },
];

/// `embedded:gjc/<상대 경로>`의 본문. 스킬(`skills/…/SKILL.md`)과 조각(`skill-fragments/…`)을 모두 찾는다.
pub fn embedded_file(relative_path: &str) -> Option<&'static str> {
    SKILLS
        .iter()
        .find(|s| s.relative_path == relative_path)
        .map(|s| s.content)
        .or_else(|| FRAGMENTS.iter().find(|f| f.relative_path == relative_path).map(|f| f.content))
}

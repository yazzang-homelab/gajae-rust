//! 워크플로 변경 가드(원본 `skill-state/workflow-mutation-guard.ts`): 계획 단계(deep-interview·ralplan·ultragoal 목표 계획·autoresearch)에서
//! 제품 파일을 바꾸는 도구 호출을 막고, `.gjc/**` 런타임 소유 경로 쓰기를 늘 막는다.

mod bash_targets;
mod decision;
mod paths;
mod state;

pub use bash_targets::{extract_bash_targets, extract_code_tool_targets, extract_github_targets};
pub use decision::{
    AUTORESEARCH_MUTATION_BLOCK_MESSAGE, DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE, Decision, GuardInput, GuardedTool, RALPLAN_MUTATION_BLOCK_MESSAGE,
    ULTRAGOAL_GOAL_PLANNING_MUTATION_BLOCK_MESSAGE, WORKFLOW_MUTATION_TOOL_NAMES, WORKFLOW_STATE_MUTATION_BLOCK_MESSAGE, assert_debug_execution_mutation_allowed,
    assert_monitor_mutation_allowed, assert_raw_paths_allowed, assert_recipe_command_allowed, assert_workflow_mutation_allowed, is_workflow_mutation_tool,
    workflow_mutation_decision, guard_tool_list,
};
pub use paths::ast_edit_preview_write_paths;
pub use state::read_visible_skill_active_state_fresh;

#[cfg(test)]
mod tests;

/// 원본 `ExtractedTargets`: 도구 인자에서 찾은 쓰기 대상.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedTargets {
    pub paths: Vec<String>,
    /// 대상을 다 알 수 없다(원본 `unknown`).
    pub unknown: bool,
    /// bash 명령이 파일 쓰기로 인식되었다(원본 `explicitMutation`).
    pub explicit_mutation: bool,
}

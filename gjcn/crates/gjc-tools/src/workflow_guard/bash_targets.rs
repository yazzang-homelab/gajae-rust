//! 작업 276: 원본 `skill-state/workflow-mutation-guard.ts`의 쓰기 대상 추출부 이식.
//! bash 명령·github·python/eval 코드 도구의 대상 경로 추출 로직을 `bash_targets/` 하위 모듈로 나눴다.

mod code;
mod consts;
mod extract;
mod sed_awk;
mod shell;

use super::ExtractedTargets;
use serde_json::Value;

/// 원본 `extractBashTargets(args)` (depth=0, perlStartupConfigured=false).
pub fn extract_bash_targets(args: &Value) -> ExtractedTargets {
    extract::extract_bash_targets(args)
}

/// 원본 `extractGithubTargets(args)`.
pub fn extract_github_targets(args: &Value) -> ExtractedTargets {
    extract::extract_github_targets(args)
}

/// 원본 `extractCodeToolTargets(toolName, args)` — "python" | "eval".
pub fn extract_code_tool_targets(tool_name: &str, args: &Value) -> ExtractedTargets {
    code::extract_code_tool_targets(tool_name, args)
}

#[cfg(test)]
mod tests;

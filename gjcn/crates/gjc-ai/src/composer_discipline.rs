//! Composer 하네스 모델(xai `grok-composer-*`, cursor `composer-*`)의 앵커·편집 규율
//! (원본 `ai/src/providers/composer-discipline.ts`).
//!
//! Composer 모델은 자체 코딩 에이전트 하네스(Cursor / Grok Build)에서 훈련돼, 범용 공급자로 돌리면 이 에이전트의 hashline
//! 편집 흐름을 깨는 습관을 보인다: 앵커 없는 셸 출력(`sed -n`, `cat`, `grep -n`)을 보고 앵커 해시를 지어내거나, python
//! heredoc으로 파일을 몰래 바꿔 앵커를 모두 무효로 만든다. 아래 문구가 요청마다 호스트 시스템 프롬프트 앞에 박는 대책이다.

use fancy_regex::Regex;
use std::sync::LazyLock;

/// 원본 `COMPOSER_MODEL_ID_PATTERN`. 어떤 공급자든 composer 하네스 모델 id에 맞는다.
/// 원본 `\d`는 ASCII 숫자만이므로 `[0-9]`로 쓴다(Rust `\d`는 유니코드 숫자까지 맞는다).
static COMPOSER_MODEL_ID_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[/:._-])(?:grok-)?composer(?:[/:._-]|(?=[0-9])|$)").expect("composer 모델 id 패턴"));

/// 원본 `isComposerHarnessModel`.
pub fn is_composer_harness_model(model_id: &str) -> bool {
    COMPOSER_MODEL_ID_PATTERN.is_match(model_id).unwrap_or(false)
}

/// 셸 거절 문구의 안정 표지(원본 `COMPOSER_BASH_POLICY_ERROR_PREFIX`).
pub const COMPOSER_BASH_POLICY_ERROR_PREFIX: &str = "Composer bash policy blocked repository file I/O.";
/// 원본 `COMPOSER_BASH_POLICY_ERROR_CODE`.
pub const COMPOSER_BASH_POLICY_ERROR_CODE: &str = "composer-bash-policy:repository-file-io";

/// 원본 `ComposerBashPolicyToolSurface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComposerBashPolicyToolSurface {
    #[default]
    Generic,
    Cursor,
}

/// 원본 `formatComposerBashPolicyError`: 모델이 보는 정책 거절 문구. 공급자 표면이 실제로 주는 도구 어휘를 쓴다.
pub fn format_composer_bash_policy_error(surface: ComposerBashPolicyToolSurface) -> String {
    let recovery = match surface {
        ComposerBashPolicyToolSurface::Cursor => {
            "Continue the same task with Cursor-native read, grep, write, or delete tools; do not retry repository file I/O through shell."
        }
        ComposerBashPolicyToolSurface::Generic => {
            "Continue the same task with find, search, read, and edit tools; do not retry repository file I/O through bash."
        }
    };
    format!("{COMPOSER_BASH_POLICY_ERROR_PREFIX} [{COMPOSER_BASH_POLICY_ERROR_CODE}] Recovery required: {recovery}")
}

/// 원본 `isComposerBashPolicyBlockedError`: 구조화된 현재 문구와 옛 표지 모두에 맞는다.
pub fn is_composer_bash_policy_blocked_error(text: &str) -> bool {
    text.contains(COMPOSER_BASH_POLICY_ERROR_PREFIX)
}

/// 원본 `isCurrentComposerBashPolicyBlockedError`: 현재 정책이 직접 낸 문구와 정확히 같을 때만 참이다.
/// 정책 문구를 인용만 한 실패한 셸 출력이 정책 차단으로 오인되지 않게 한다.
pub fn is_current_composer_bash_policy_blocked_error(text: &str) -> bool {
    text == format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic)
        || text == format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Cursor)
}

/// 범용 Composer 에이전트 루프의 단발 복구 지시(원본 `COMPOSER_BASH_POLICY_RECOVERY_PROMPT`).
pub const COMPOSER_BASH_POLICY_RECOVERY_PROMPT: &str = include_str!("../prompts/composer-bash-policy-recovery.md");
/// Cursor 원격 도구 표면용 단발 복구 지시(원본 `CURSOR_COMPOSER_BASH_POLICY_RECOVERY_PROMPT`).
pub const CURSOR_COMPOSER_BASH_POLICY_RECOVERY_PROMPT: &str = include_str!("../prompts/cursor-composer-bash-policy-recovery.md");
/// 원본 `COMPOSER_EDIT_DISCIPLINE_PROMPT`(원본은 TS 템플릿 리터럴, 여기서는 같은 바이트의 파일).
pub const COMPOSER_EDIT_DISCIPLINE_PROMPT: &str = include_str!("../prompts/composer-edit-discipline.md");
/// 원본 `CURSOR_COMPOSER_EDIT_DISCIPLINE_PROMPT`. Cursor는 도구 어휘가 달라 따로 둔다.
pub const CURSOR_COMPOSER_EDIT_DISCIPLINE_PROMPT: &str = include_str!("../prompts/cursor-composer-edit-discipline.md");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 모델_id_판별은_원본_사례와_같다() {
        for id in ["grok-composer-2.5-fast", "composer-1", "composer2.5-fast", "cursor/composer2.5-fast", "Grok-Composer-Next", "grok-build/grok-composer-2.5-fast", "xai/grok-composer-2.5-fast"] {
            assert!(is_composer_harness_model(id), "{id}");
        }
        for id in ["grok-4.3", "gpt-5", "decomposer", "composerish", "decomposer-2.5", "mycomposer-2.5-fast", "mycomposer2.5-fast", ""] {
            assert!(!is_composer_harness_model(id), "{id}");
        }
    }

    #[test]
    fn 정책_오류_판별() {
        let generic = format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic);
        assert!(generic.contains(COMPOSER_BASH_POLICY_ERROR_CODE));
        assert!(is_composer_bash_policy_blocked_error(&generic));
        assert!(is_current_composer_bash_policy_blocked_error(&generic));
        assert!(is_current_composer_bash_policy_blocked_error(&format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Cursor)));

        let legacy = format!("{COMPOSER_BASH_POLICY_ERROR_PREFIX} Use find, search, read, and edit tools.");
        assert!(!legacy.contains(COMPOSER_BASH_POLICY_ERROR_CODE));
        assert!(is_composer_bash_policy_blocked_error(&legacy));
        assert!(!is_current_composer_bash_policy_blocked_error(&legacy));

        assert!(!is_composer_bash_policy_blocked_error("Command failed with exit code 1"));
        let quoted = format!("Test failure output:\n{generic}\nCommand exited with code 1");
        assert!(is_composer_bash_policy_blocked_error(&quoted));
        assert!(!is_current_composer_bash_policy_blocked_error(&quoted));
    }

    #[test]
    fn 규율_문구_어휘() {
        for needle in [
            "find tool",
            "search tool",
            "read tool",
            "NEVER inspect repository files through shell commands",
            "ls, find, fd, cat, sed, awk, grep, rg, head, tail, less, more",
            "NEVER mutate files through shell redirection",
            "Tool-call arguments must be the exact JSON/schema object",
            "A shell command string must contain only the command itself",
        ] {
            assert!(COMPOSER_EDIT_DISCIPLINE_PROMPT.contains(needle), "{needle}");
        }
        assert!(COMPOSER_EDIT_DISCIPLINE_PROMPT.starts_with("File-editing discipline for this Composer harness"));
        assert!(!COMPOSER_EDIT_DISCIPLINE_PROMPT.ends_with('\n'));
        assert!(CURSOR_COMPOSER_EDIT_DISCIPLINE_PROMPT.contains("Cursor-native read and grep"));
        for word in ["find tool", "search tool", "edit tool"] {
            assert!(!CURSOR_COMPOSER_EDIT_DISCIPLINE_PROMPT.contains(word), "{word}");
        }
        assert!(CURSOR_COMPOSER_BASH_POLICY_RECOVERY_PROMPT.contains("Cursor"));
    }

    #[test]
    fn 프롬프트는_원본_파일_그대로다() {
        let upstream = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../upstream/packages/ai/src/prompts");
        for (ours, file) in [
            (COMPOSER_BASH_POLICY_RECOVERY_PROMPT, "composer-bash-policy-recovery.md"),
            (CURSOR_COMPOSER_BASH_POLICY_RECOVERY_PROMPT, "cursor-composer-bash-policy-recovery.md"),
            (CURSOR_COMPOSER_EDIT_DISCIPLINE_PROMPT, "cursor-composer-edit-discipline.md"),
        ] {
            if let Ok(original) = std::fs::read_to_string(upstream.join(file)) {
                assert_eq!(ours, original, "{file}");
            }
        }
    }
}

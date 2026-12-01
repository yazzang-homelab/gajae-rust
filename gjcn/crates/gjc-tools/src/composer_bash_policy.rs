//! Composer 하네스 모델의 셸 저장소 파일 I/O 차단(원본 `coding-agent/src/tools/composer-bash-policy.ts`).
//!
//! Composer 모델은 `cat`·`sed -n`·python heredoc 같은 앵커 없는 셸 경로로 파일을 읽고 써서 hashline 편집을 깬다.
//! 활성 모델이 Composer일 때 bash는 허용 목록의 터미널 작업(시험·빌드·git 상태 등)만 돌리고 나머지는 거절한다.

use fancy_regex::Regex;
use gjc_ai::composer_discipline::{ComposerBashPolicyToolSurface, format_composer_bash_policy_error, is_composer_harness_model};
use std::sync::LazyLock;

/// 정책이 거절한 결과. 원본 `{ allowed: false, reason, message, surface }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerBashPolicyBlock {
    pub reason: &'static str,
    pub message: String,
    pub surface: ComposerBashPolicyToolSurface,
}

/// 원본 `BLOCK_PATTERNS`. 순서까지 같다. JS의 `\d`·`\w`는 ASCII뿐이라 `[0-9]`·`[A-Za-z0-9_]`로 쓴다.
const BLOCK_PATTERNS: &[(&str, &str)] = &[
    ("pipe", r"\|"),
    ("process-substitution", r"<[>(]"),
    ("heredoc", r"<<[-~]?"),
    ("command-substitution", r"\$\(|`"),
    ("redirection", r"(^|[^<>])(?:>>?|<)(?!=)"),
    ("tee", r"(?:^|[;&|\s])tee(?:\s|$)"),
    ("shell-file-read-discovery", r"(?:^|[;&|()\s])(?:\S*/)?(?:cat|head|tail|less|more|grep|rg|find|fd|tree|ls)\b"),
    ("shell-file-mutation", r"(?:^|[;&|()\s])(?:\S*/)?(?:cp|mv|rm|touch|mkdir|chmod|chown|ln)\b"),
    ("sed-print", r"(?:^|[;&|()\s])sed\s+(?:-[^\s]*n\b|.*\bp\b)"),
    ("awk-print", r"(?:^|[;&|()\s])awk\b"),
    ("git-ls-files", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+ls-files\b"),
    ("git-grep", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+grep\b"),
    ("git-show-path", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+show\s+\S+:\S+"),
    ("git-diff", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+diff(?:\s|$)"),
    ("git-cat-file", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+cat-file\b"),
    ("git-show-discovery", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+show\b.*(?:--name-only|--name-status|--stat)"),
    ("git-log-path-discovery", r"(?:^|[;&|()\s])git(?:\s+-C\s+\S+)?\s+log\b.*(?:--name-only|--name-status|--stat)"),
    ("sed-in-place", r"(?:^|[;&|()\s])sed\s+-[^\s]*i\b"),
    ("perl-in-place", r"(?:^|[;&|()\s])perl\s+-[^\s]*p[^\s]*i\b"),
    (
        "script-file-io",
        r"(?s)(?:^|[;&|()\s])(?:python3?|node|bun)\s+(?:-\s*<<|-c\b|-e\b|--eval\b).*?(?:read_text|read_bytes|write_text|iterdir|listdir|glob\.glob|readFile|readFileSync|writeFile|writeFileSync|readdir|readdirSync|stat|statSync|cpSync|rmSync|mkdirSync|createReadStream|createWriteStream|Bun\.file|Bun\.write|fs\.readFile|fs\.writeFile|fs\.readdir|fs\.stat|fs\.cp|fs\.rm|fs\.mkdir|open\s*\()",
    ),
    ("contaminated-command", r"(?im)```|^\s*(?:I\s+(?:will|need|am going)|We\s+(?:need|will)|First[, ]|Now[, ]|Let's)\b"),
];

/// 원본 `ALLOWED_TERMINAL_PATTERNS`.
const ALLOWED_TERMINAL_PATTERNS: &[&str] = &[
    r"^bun\s+test(?:\s+[A-Za-z0-9_./:@=-]+)*$",
    r"^bun\s+run\s+(?:check(?::[A-Za-z0-9_-]+)?|test(?::[A-Za-z0-9_-]+)?|build(?::[A-Za-z0-9_-]+)?)(?:\s+[A-Za-z0-9_./:@=-]+)*$",
    r"^bun\s+--version$",
    r"^mise\s+x\s+bun@[0-9]+\.[0-9]+\.[0-9]+\s+--\s+bun\s+test(?:\s+[A-Za-z0-9_./:@=-]+)*$",
    r"^mise\s+x\s+bun@[0-9]+\.[0-9]+\.[0-9]+\s+--\s+bun\s+run\s+(?:check(?::[A-Za-z0-9_-]+)?|test(?::[A-Za-z0-9_-]+)?|build(?::[A-Za-z0-9_-]+)?)(?:\s+[A-Za-z0-9_./:@=-]+)*$",
    r"^cargo\s+(?:test|check|build)(?:\s+[A-Za-z0-9_./:@=-]+)*$",
    r"^git\s+status(?:\s+--short)?(?:\s+--branch)?$",
    r"^git\s+rev-parse\s+HEAD$",
    r"^npm\s+--version$",
    r"^pnpm\s+--version$",
    r"^yarn\s+--version$",
];

static BLOCKS: LazyLock<Vec<(&'static str, Regex)>> =
    LazyLock::new(|| BLOCK_PATTERNS.iter().map(|(id, pattern)| (*id, Regex::new(pattern).unwrap_or_else(|e| panic!("bash 정책 패턴 {id}: {e}")))).collect());
static ALLOWED: LazyLock<Vec<Regex>> =
    LazyLock::new(|| ALLOWED_TERMINAL_PATTERNS.iter().map(|pattern| Regex::new(pattern).unwrap_or_else(|e| panic!("bash 허용 패턴 {pattern}: {e}"))).collect());
static CURSOR_MODEL_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[/:._-])cursor(?:[/:._-]|$)").expect("cursor 표지 패턴"));

/// 정규식 오류(역추적 한도)는 맞은 것으로 본다. 정책은 닫힌 쪽으로 실패한다.
fn matches(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(true)
}

fn is_allowed_terminal_command(command: &str) -> bool {
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    ALLOWED.iter().any(|pattern| matches(pattern, &normalized))
}

/// 원본 `isComposerBashPolicyModel`.
pub fn is_composer_bash_policy_model(model_id: Option<&str>) -> bool {
    model_id.is_some_and(|id| !id.is_empty() && is_composer_harness_model(id))
}

/// 원본 `resolveComposerBashPolicyToolSurface`.
pub fn resolve_composer_bash_policy_tool_surface(model_id: Option<&str>, provider: Option<&str>) -> ComposerBashPolicyToolSurface {
    if provider.is_some_and(|p| p.to_lowercase() == "cursor") {
        return ComposerBashPolicyToolSurface::Cursor;
    }
    if matches(&CURSOR_MODEL_MARKER, model_id.unwrap_or("")) { ComposerBashPolicyToolSurface::Cursor } else { ComposerBashPolicyToolSurface::Generic }
}

/// 원본 `checkComposerBashPolicy`. Composer 모델이 아니면 통과다.
pub fn check_composer_bash_policy(model_id: Option<&str>, provider: Option<&str>, commands: &[&str]) -> Result<(), ComposerBashPolicyBlock> {
    if !is_composer_bash_policy_model(model_id) {
        return Ok(());
    }
    let surface = resolve_composer_bash_policy_tool_surface(model_id, provider);
    let message = format_composer_bash_policy_error(surface);
    for command in commands {
        for (id, pattern) in BLOCKS.iter() {
            if matches(pattern, command) {
                return Err(ComposerBashPolicyBlock { reason: id, message, surface });
            }
        }
        if !is_allowed_terminal_command(command) {
            return Err(ComposerBashPolicyBlock { reason: "not-allowlisted", message, surface });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPOSER_MODEL: &str = "grok-build/grok-composer-2.5-fast";

    fn generic_error() -> String {
        format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic)
    }

    #[test]
    fn composer_모델만_대상이다() {
        assert!(is_composer_bash_policy_model(Some("xai/grok-composer-2.5-fast")));
        assert!(is_composer_bash_policy_model(Some("cursor/composer2.5-fast")));
        assert!(!is_composer_bash_policy_model(Some("gpt-5.5")));
        assert!(!is_composer_bash_policy_model(Some("decomposer-2.5")));
        assert!(!is_composer_bash_policy_model(None));
    }

    #[test]
    fn 저장소_파일_입출력은_차단한다() {
        let blocked = [
            "cat src/secret.ts",
            "/bin/cat src/secret.ts",
            "'cat' src/file.ts",
            "\"cat\" src/file.ts",
            "c\\at src/file.ts",
            "head -n 20 src/file.ts",
            "sed -n '1,20p' src/file.ts",
            "awk '{print}' src/file.ts",
            "grep -R needle src",
            "rg needle src",
            "find src -name '*.ts'",
            "fd target src",
            "tree src",
            "ls src",
            "git ls-files '*.ts'",
            "git cat-file -p HEAD:src/file.ts",
            "git show --name-only HEAD",
            "git show --stat HEAD",
            "git grep needle",
            "git --no-pager grep needle",
            "git -c core.pager=cat show HEAD:src/file.ts",
            "git --git-dir=.git ls-files",
            "git show HEAD:src/file.ts",
            "git diff",
            "git log --name-only -1",
            "cp src/a.ts src/b.ts",
            "mv src/a.ts src/b.ts",
            "rm src/a.ts",
            "touch src/new.ts",
            "mkdir src/newdir",
            "chmod 644 src/a.ts",
            "chown user src/a.ts",
            "python -c \"open('src/file.ts').read()\"",
            "python -c \"from pathlib import Path; Path('src/file.ts').read_bytes()\"",
            "python -c \"import os; print(os.listdir('src'))\"",
            "python -c \"from pathlib import Path; print(list(Path('src').iterdir()))\"",
            "python -c \"import os; print(list(os.scandir('src')))\"",
            "python -c \"from pathlib import Path; Path('src/file.ts').unlink()\"",
            "python -c \"import shutil; shutil.copyfile('a','b')\"",
            "node --input-type=module -e \"import fs from 'node:fs'; fs.readdirSync('src')\"",
            "node -e \"require('fs').readdirSync('src')\"",
            "node -e \"require('fs').statSync('src/file.ts')\"",
            "node -e \"require('fs').rmSync('src/file.ts')\"",
            "node -e \"require('fs').writeFileSync('x','y')\"",
            "bun -e \"await Bun.file('x').text()\"",
            "printf x > src/file.ts",
            "printf x | tee src/file.ts",
            "cat <(printf x)",
            "python - <<'PY'\nfrom pathlib import Path\nPath('x').read_text()\nPY",
            "I will now run bun test packages/coding-agent/test/tools/composer-bash-policy.test.ts",
        ];
        for command in blocked {
            let result = check_composer_bash_policy(Some(COMPOSER_MODEL), None, &[command]);
            let block = result.expect_err(command);
            assert_eq!(block.message, generic_error(), "{command}");
        }
    }

    #[test]
    fn 터미널_작업은_허용한다() {
        for command in [
            "bun test packages/coding-agent/test/tools/composer-bash-policy.test.ts",
            "bun run check:types",
            "cargo test -p pi-natives",
            "git status --short --branch",
            "git rev-parse HEAD",
            "npm --version",
            "pnpm --version",
            "yarn --version",
            "mise x bun@1.4.0 -- bun test packages/coding-agent/test/tools/composer-bash-policy.test.ts",
        ] {
            assert_eq!(check_composer_bash_policy(Some(COMPOSER_MODEL), None, &[command]), Ok(()), "{command}");
        }
    }

    #[test]
    fn 차단_사유는_원본_패턴_이름이다() {
        let reason = |command: &str| check_composer_bash_policy(Some(COMPOSER_MODEL), None, &[command]).unwrap_err().reason;
        assert_eq!(reason("echo a | wc"), "pipe");
        assert_eq!(reason("cat <(printf x)"), "process-substitution");
        assert_eq!(reason("printf x > f"), "redirection");
        assert_eq!(reason("cat f"), "shell-file-read-discovery");
        assert_eq!(reason("python3 -c \"open('f')\""), "script-file-io");
        assert_eq!(reason("echo hi"), "not-allowlisted");
        // `>` 바로 뒤가 `=`면 원본 `(?!=)` 때문에 리다이렉션으로 보지 않는다(허용 목록에는 없어 어차피 거절).
        assert_eq!(reason("echo a>=b"), "not-allowlisted");
    }

    #[test]
    fn 원본_상대_명령과_변환_명령을_모두_검사한다() {
        let result = check_composer_bash_policy(Some(COMPOSER_MODEL), None, &["cd repo && cat src/secret.ts", "cat src/secret.ts"]);
        assert!(result.is_err());
    }

    #[test]
    fn cursor_표면은_cursor_어휘를_쓴다() {
        let block = check_composer_bash_policy(Some("composer-2.5"), Some("cursor"), &["cat src/secret.ts"]).unwrap_err();
        assert_eq!(block.surface, ComposerBashPolicyToolSurface::Cursor);
        assert_eq!(block.message, format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Cursor));
        assert!(block.message.contains("Cursor-native read, grep, write, or delete"));
        assert!(!block.message.contains("find, search, read, and edit tools"));

        let block = check_composer_bash_policy(Some("cursor/composer-2.5"), None, &["cat src/secret.ts"]).unwrap_err();
        assert_eq!(block.message, format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Cursor));
    }

    #[test]
    fn composer가_아니면_통과다() {
        assert_eq!(check_composer_bash_policy(Some("openai-codex/gpt-5.5"), None, &["cat src/secret.ts"]), Ok(()));
        assert_eq!(check_composer_bash_policy(None, None, &["cat src/secret.ts"]), Ok(()));
    }
}

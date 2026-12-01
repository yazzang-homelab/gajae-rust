//! 원본 `hasPerlStartupAssignment`(3229)·`extractBashTargets`(3264)·`extractGithubTargets`(3420)
//! 및 `isGithubReadOnlyArgs`/`githubOp`(github-side-effect.ts 59·65줄).

use super::consts::*;
use super::sed_awk::{
    collect_awk_program_writes, collect_interpreter_one_liner_writes, collect_sed_script_writes,
};
use super::shell::{
    command_list_segments, command_position_words, extract_substitution_bodies, is_device_sink_path,
    mask_heredoc_bodies, mask_quoted_spans,
};
use super::ExtractedTargets;
use serde_json::Value;
use std::sync::LazyLock;

/// 원본 `hasPerlStartupAssignment` (3229줄).
fn has_perl_startup_assignment(dequoted_view: &str) -> bool {
    // `dequotedView.replace(/([<>])&(?=\s*(?:\d|-))/g, "$1")` — `>&1` 계열 dup을 떼어낸다.
    static REDIR_AMP_RE: LazyLock<FRegex> =
        LazyLock::new(|| fre(r"([<>])&(?=\s*(?:[0-9]|-))"));
    static PERL_EXPORT_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?:^|\s)PERL5(?:OPT|DB)[=_]"));
    static ENV_PERL_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^PERL5(?:OPT|DB)[=_]"));
    static ASSIGN_PERL_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^PERL5(?:OPT|DB)="));
    static ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_]+="));
    static BARE_REDIRECT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]*[<>]+$"));

    let view = REDIR_AMP_RE.replace_all(dequoted_view, "$1").into_owned();
    command_list_segments(&view).iter().any(|segment| {
        let words = command_position_words(segment);
        let command = words.first().cloned().unwrap_or_default();
        if !command.is_empty()
            && ["export", "declare", "typeset", "local", "readonly"].contains(&command.as_str())
        {
            return PERL_EXPORT_RE.is_match(segment);
        }
        let mut operand = false;
        let mut wrapper = false;
        let mut env = false;
        for word in segment.split_whitespace() {
            if operand {
                operand = false;
                continue;
            }
            if SHELL_REDIRECTION_TOKEN_RE.is_match(word) {
                operand = BARE_REDIRECT_RE.is_match(word);
                continue;
            }
            if SHELL_RESERVED_PREFIX_WORDS.contains(word) {
                continue;
            }
            if SHELL_COMMAND_WRAPPER_WORDS.contains(word) || word == "env" {
                wrapper = true;
                env = env || word == "env";
                continue;
            }
            if wrapper && word.starts_with('-') {
                operand = ["-n", "-u", "--unset", "-C", "--chdir", "-a", "--argv0"].contains(&word);
                continue;
            }
            if env && ENV_PERL_RE.is_match(word) {
                return true;
            }
            if !ASSIGN_RE.is_match(word) {
                break;
            }
            if ASSIGN_PERL_RE.is_match(word) {
                return true;
            }
        }
        false
    })
}

/// JS truthiness: `env?.PERL5OPT`는 비어 있지 않은 값일 때만 참.
fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// 원본 `extractBashTargets`의 공개 진입 (depth=0, perlStartupConfigured=false).
pub(super) fn extract_bash_targets(args: &Value) -> ExtractedTargets {
    let record = get_record(args);
    let command = record
        .and_then(|r| r.get("command"))
        .map(safe_str)
        .unwrap_or("");
    let env = record.and_then(|r| r.get("env")).and_then(get_record);
    let env_perl = env.is_some_and(|e| {
        json_truthy(e.get("PERL5OPT")) || json_truthy(e.get("PERL5DB"))
    });
    extract_bash_targets_inner(command, env_perl, 0, false)
}

/// 원본 `extractBashTargets` 본체 (3264줄). `env_perl`은 인자 레코드 `env`의
/// `PERL5OPT`/`PERL5DB` truthy 합성값이다.
pub(super) fn extract_bash_targets_inner(
    command: &str,
    env_perl: bool,
    depth: usize,
    perl_startup_configured: bool,
) -> ExtractedTargets {
    let mut targets = ExtractedTargets::default();
    if command.trim().is_empty() {
        targets.unknown = true;
        return targets;
    }
    let heredoc = mask_heredoc_bodies(command);
    let scanned = mask_quoted_spans(&heredoc.masked);
    let perl_startup_configured = perl_startup_configured
        || env_perl
        || std::env::var("PERL5OPT").is_ok_and(|v| !v.is_empty())
        || std::env::var("PERL5DB").is_ok_and(|v| !v.is_empty())
        || has_perl_startup_assignment(&scanned.dequoted);

    // 리터럴 `sh|bash|zsh -c '<script>'` 페이로드는 실제 명령 목록이다 — 재귀 스캔.
    for caps in BASH_NESTED_SHELL_RE.captures_iter(command) {
        if depth >= 2 {
            targets.explicit_mutation = true;
            targets.unknown = true;
            break;
        }
        let nested_command = caps
            .get(2)
            .or_else(|| caps.get(4))
            .map(|m| m.as_str())
            .unwrap_or("");
        let nested = extract_bash_targets_inner(nested_command, false, depth + 1, perl_startup_configured);
        for nested_path in &nested.paths {
            add_path_str(&mut targets, nested_path);
        }
        if nested.unknown {
            targets.unknown = true;
        }
        if nested.explicit_mutation {
            targets.explicit_mutation = true;
        }
    }

    // `$(...)`/백틱도 `sh -c`처럼 중첩 명령 목록이다 — 본문마다 재귀 스캔.
    for substitution in extract_substitution_bodies(&heredoc.masked) {
        if depth >= 2 || !substitution.balanced {
            targets.explicit_mutation = true;
            targets.unknown = true;
            break;
        }
        let nested = extract_bash_targets_inner(&substitution.body, false, depth + 1, perl_startup_configured);
        for nested_path in &nested.paths {
            add_path_str(&mut targets, nested_path);
        }
        if nested.unknown {
            targets.unknown = true;
        }
        if nested.explicit_mutation {
            targets.explicit_mutation = true;
        }
    }

    // 데이터 소비자로 가는 heredoc 본문은 불활성 문서다 — 구문 문서가 변이를 위장 못 하게 마스크.
    if heredoc.opaque_expansion || heredoc.mutating_consumer {
        targets.explicit_mutation = true;
        targets.unknown = true;
    }
    // 균형 못 잡은 live 치환 구문은 변이를 스캐너에서 숨기면 안 된다.
    if scanned.unmodeled {
        targets.explicit_mutation = true;
        targets.unknown = true;
    }
    if BASH_HEREDOC_OPAQUE_INTERPRETER_WRITE_RE.is_match(&heredoc.masked) {
        targets.explicit_mutation = true;
        targets.unknown = true;
    }
    // `exec 1<>file`은 디스크립터를 다시 묶어 이후 `>/dev/null`이 장치에 닿지 않을 수 있다.
    if BASH_EXEC_REDIRECT_RE.is_match(&scanned.masked) {
        targets.explicit_mutation = true;
        targets.unknown = true;
    }
    for caps in BASH_EXTENDED_WRITE_RE.captures_iter(&scanned.masked).flatten() {
        targets.explicit_mutation = true;
        let cleaned = clean_shell_word(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        if cleaned.is_empty() {
            targets.unknown = true;
        } else if !is_device_sink_path(&cleaned) {
            add_path_str(&mut targets, &cleaned);
        }
    }
    for caps in BASH_DD_OUTPUT_RE.captures_iter(&scanned.masked) {
        targets.explicit_mutation = true;
        let parts: Vec<String> = shell_words(caps.get(1).map(|m| m.as_str()).unwrap_or(""))
            .iter()
            .map(|w| clean_shell_word(w))
            .collect();
        // `of=`는 전부 본다: GNU dd는 마지막 것을 적용해 `of=/dev/null of=real.ts`는 real.ts를 쓴다.
        let outputs: Vec<&String> = parts.iter().filter(|p| p.starts_with("of=")).collect();
        if outputs.is_empty() {
            targets.unknown = true;
        }
        for output in outputs {
            let output_path = clean_shell_word(&output[3..]);
            if output_path.is_empty() {
                targets.unknown = true;
            } else if !is_device_sink_path(&output_path) {
                add_path_str(&mut targets, &output_path);
            }
        }
    }
    for caps in BASH_IN_PLACE_MUTATION_COMMAND_RE.captures_iter(&scanned.dequoted) {
        let parts: Vec<String> = shell_words(caps.get(1).map(|m| m.as_str()).unwrap_or(""))
            .iter()
            .map(|w| clean_shell_word(w))
            .collect();
        static INPLACE_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^-.*i"));
        if !parts.iter().any(|p| INPLACE_FLAG_RE.is_match(p)) {
            continue;
        }
        targets.explicit_mutation = true;
        let target = parts.iter().rev().find(|p| !p.is_empty() && !p.starts_with('-'));
        match target {
            Some(t) => add_path_str(&mut targets, t),
            None => targets.unknown = true,
        }
    }
    for caps in BASH_MUTATION_COMMAND_RE.captures_iter(&scanned.masked) {
        let redirected = caps.get(2).map(|m| m.as_str().trim());
        let Some(redirected) = redirected else { continue };
        if redirected.is_empty() {
            continue;
        }
        targets.explicit_mutation = true;
        let cleaned = clean_shell_word(redirected);
        // 따옴표 제거 결과가 비면(`>" src.ts"`) 안전한 no-op이 아니라 잘린 파스다.
        if cleaned.is_empty() {
            targets.unknown = true;
        } else if !is_device_sink_path(&cleaned) {
            add_path_str(&mut targets, &cleaned);
        }
    }
    for caps in BASH_MUTATION_COMMAND_RE.captures_iter(&scanned.dequoted) {
        // 리다이렉션은 위의 구문 뷰에서 뽑는다 — 이 dequoted 뷰는 따옴표 쪼갠 명령어
        // (`r"m"`)와 따옴표 피연산자(`rm "src/product.ts"`)를 위한 것이다.
        if caps.get(2).is_some() {
            continue;
        }
        targets.explicit_mutation = true;
        let parts = shell_words(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
        let command_name = BASH_MUTATION_COMMAND_NAME_RE
            .captures(caps.get(0).unwrap().as_str())
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_lowercase())
            .unwrap_or_default();
        let chmod_mode_index = if command_name == "chmod" {
            parts.iter().position(|p| BASH_CHMOD_MODE_RE.is_match(&clean_shell_word(p)))
        } else {
            None
        };
        let target_parts: Vec<&String> = if matches!(
            command_name.as_str(),
            "cp" | "mv" | "install" | "truncate" | "ln"
        ) {
            parts.iter().rev().take(1).collect()
        } else if command_name == "chmod" && chmod_mode_index.is_some() {
            parts
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != chmod_mode_index)
                .map(|(_, p)| p)
                .collect()
        } else {
            parts.iter().collect()
        };
        let mut extracted_target = false;
        for part in target_parts {
            let cleaned = clean_shell_word(part);
            if cleaned.is_empty() || cleaned.starts_with('-') {
                continue;
            }
            // 리다이렉션/heredoc 연산자 단어(`>/dev/null`, `<<'DOC'`, `2>&1`)는 인자 경로가 아니다.
            static REDIR_WORD_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]*[<>]"));
            if REDIR_WORD_RE.is_match(&cleaned) {
                continue;
            }
            add_path_str(&mut targets, &cleaned);
            extracted_target = true;
        }
        // 인식된 변이자인데 귀속 가능한 피연산자가 없으면 안전한 no-op이 아니다 — fail closed.
        if !extracted_target {
            targets.unknown = true;
        }
    }
    // `sed w file`·`s///w file`은 `-i` 없이도 쓰고, awk `print > "file"`은 프로그램 내부 쓰기다.
    collect_interpreter_one_liner_writes(&heredoc.masked, &mut targets, depth, perl_startup_configured);
    collect_sed_script_writes(&heredoc.masked, &mut targets);
    collect_awk_program_writes(&heredoc.masked, &mut targets);
    targets
}

/// 원본 `githubOp` (github-side-effect.ts 59줄).
fn github_op(args: &Value) -> Option<&str> {
    get_record(args)?.get("op")?.as_str()
}

/// 원본 `isGithubReadOnlyArgs` (github-side-effect.ts 65줄): 알려진 읽기 전용 op만 참.
fn is_github_read_only_args(args: &Value) -> bool {
    github_op(args).is_some_and(|op| GITHUB_READ_ONLY_OPS.contains(op))
}

/// 원본 `extractGithubTargets` (3420줄): 읽기 전용은 변이 없음, 나머지는 fail-closed.
pub(super) fn extract_github_targets(args: &Value) -> ExtractedTargets {
    if is_github_read_only_args(args) {
        return ExtractedTargets::default();
    }
    ExtractedTargets { paths: Vec::new(), unknown: true, explicit_mutation: true }
}

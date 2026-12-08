//! 원본 상단 상수·정규식(대략 60~202줄)과 공통 헬퍼(`safeString`·`getRecord`·`addPath`·`shellWords`·`cleanShellWord`).
//! JS와 Rust 정규식 의미 맞추기:
//! - JS `\w`/`[A-Za-z0-9_]`와 `\d`/`[0-9]`는 ASCII 전용이므로 그대로 전개(fancy 포함).
//! - JS `\b`는 regex 크레이트의 `(?-u:\b)`로 옮긴다. fancy_regex는 `(?-u)`를 지원하지 않으므로
//!   fancy 패턴 안에서는 `JS_B`(lookaround로 전개한 ASCII 단어 경계)를 박는다.
//! - lookahead/lookbehind·백레퍼런스는 fancy_regex, 나머지는 regex.
//! - `matchAll`의 `/g` 반복은 `captures_iter`, `/i`는 `(?i)` 접두로 옮겼다.
//! - JS `.`은 `\r`/`\u2028`/`\u2029`도 매치하지 않지만 Rust `.`은 매치한다 — 드문 차이로 남긴다.

use super::ExtractedTargets;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

pub(super) use fancy_regex::Regex as FRegex;
pub(super) use regex::Regex;

pub(super) fn fre(pattern: &str) -> FRegex {
    FRegex::new(pattern).expect("컴파일 상수 정규식")
}
pub(super) fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("컴파일 상수 정규식")
}

/// JS `\b`(ASCII 단어 경계)의 fancy_regex용 전개 — `(?-u)`를 쓸 수 없어 lookaround로 푼다.
pub(super) const JS_B: &str =
    r"(?:(?<![A-Za-z0-9_])(?=[A-Za-z0-9_])|(?<=[A-Za-z0-9_])(?![A-Za-z0-9_]))";

// ---------- 공통 헬퍼 ----------

/// 원본 `safeString` (252줄).
pub(super) fn safe_str(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// 원본 `getRecord` (512줄).
pub(super) fn get_record(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// 원본 `addPath` (506줄): 공백을 깎고 비어 있지 않으면 대상에 넣는다.
pub(super) fn add_path_str(targets: &mut ExtractedTargets, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        targets.paths.push(trimmed.to_string());
    }
}

/// 바이트 인덱스 `i`가 문자 경계에 있으면 그 문자를 돌려준다(JS `s[i]`의 BMP 판본).
pub(super) fn char_at(s: &str, i: usize) -> Option<char> {
    s.get(i..)?.chars().next()
}

/// 인덱스 `i`의 문자 바이트 길이. 경계가 아니거나 범위 밖이면 1.
pub(super) fn char_len(s: &str, i: usize) -> usize {
    char_at(s, i).map(char::len_utf8).unwrap_or(1)
}

/// JS `/\s/` 문자 판정: `char::is_whitespace`(unicode White_Space)로 옮겼다 — `\uFEFF`만 차이.
pub(super) fn is_space(c: char) -> bool {
    c.is_whitespace()
}

/// JS `/\w/` 문자 판정: ASCII 전용.
pub(super) fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `dequoteData` 공용 규칙: `/[\w./-]/`이면 문자 그대로, 아니면 `_`.
pub(super) fn dequote_data(c: char) -> char {
    if is_word(c) || matches!(c, '.' | '/' | '-') {
        c
    } else {
        '_'
    }
}

/// 원본 `shellWords` (600줄): `(?:[^\s'"\\]+|'[^']*'|"[^"]*")+` 전부 수집.
pub(super) fn shell_words(args_text: &str) -> Vec<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?:[^\s'"\\]+|'[^']*'|"[^"]*")+"#));
    RE.find_iter(args_text).map(|m| m.as_str().to_string()).collect()
}

/// 원본 `cleanShellWord` (604줄): `^['"]|['"]$` 제거.
pub(super) fn clean_shell_word(value: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| re(r#"^['"]|['"]$"#));
    RE.replace_all(value, "").into_owned()
}

// ---------- 상수·정규식 (60~202줄) ----------

/// 원본 `DEVICE_SINK_PATHS` (66줄): `/dev/null`만 면제.
pub(super) static DEVICE_SINK_PATHS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| ["/dev/null"].into_iter().collect());

/// 원본 `BASH_EXTENDED_WRITE_RE` (68줄): `>|`, `<>`, 경로로의 `>&` (lookahead → fancy).
pub(super) static BASH_EXTENDED_WRITE_RE: LazyLock<FRegex> = LazyLock::new(|| {
    fre(r"(?:>\||<>|>&(?![\s;&|]*(?:[0-9]+|-)(?:[\s;&|]|$)))\s*([^\s;&|]+)")
});

/// 원본 `BASH_EXEC_REDIRECT_RE` (70줄, /i).
pub(super) static BASH_EXEC_REDIRECT_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|[;&|\n])\s*(?:sudo\s+)?exec(?-u:\b)[^;&|\n]*[<>]"));

/// 원본 `BASH_COMMAND_WRAPPER_SOURCE` (82줄) — 다른 정규식에 박히는 소스 문자열.
pub(super) const BASH_COMMAND_WRAPPER_SOURCE: &str =
    r"(?:(?:command|builtin|exec|nohup|nice|ionice|stdbuf|setsid|time|env)\s+(?:-[^\s]+\s+(?:[0-9]+\s+)?|[A-Za-z0-9_]+=[^\s]*\s+)*)*";

/// 원본 `BASH_COMMAND_POSITION_KEYWORD_RE` (90줄, /gi; lookahead → fancy).
pub(super) static BASH_COMMAND_POSITION_KEYWORD_RE: LazyLock<FRegex> =
    LazyLock::new(|| fre(r"(?i)(?:^|[;&|(\n{}])\s*(?:then|else|elif|do|in|\{|!)(?=\s)"));

/// 원본 `BASH_MUTATION_COMMAND_RE` (91줄, /gi).
pub(super) static BASH_MUTATION_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)(?:^|[;&|(\n])\s*(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|()]*\/)?(?:tee|touch|rm|mkdir|cp|mv|install|truncate|chmod|ln)(?-u:\b)([^;&|()\n]*)|(?:^|[^<>])(?:>>?|[0-9]>>?)\s*([^\s;&|]+)",
        BASH_COMMAND_WRAPPER_SOURCE
    ))
});

/// 원본 `BASH_MUTATION_COMMAND_NAME_RE` (96줄, /i).
pub(super) static BASH_MUTATION_COMMAND_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)(?:^|[;&|(\n])\s*(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|()]*\/)?(tee|touch|rm|mkdir|cp|mv|install|truncate|chmod|ln)(?-u:\b)",
        BASH_COMMAND_WRAPPER_SOURCE
    ))
});

/// 원본 `BASH_CHMOD_MODE_RE` (100줄).
pub(super) static BASH_CHMOD_MODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:[0-7]{1,4}|(?:[ugoa]*[+=-][rwxXstugo]*)(?:,[ugoa]*[+=-][rwxXstugo]*)*)$")
});

/// 원본 `BASH_IN_PLACE_MUTATION_COMMAND_RE` (101줄, /gi).
pub(super) static BASH_IN_PLACE_MUTATION_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)(?:^|[;&|(\n])\s*(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|()]*\/)?(?:sed|perl)(?-u:\b)([^;&|()\n]*)",
        BASH_COMMAND_WRAPPER_SOURCE
    ))
});

/// 원본 `BASH_INTERPRETER_WRITE_API_PATTERNS` (111줄).
pub(super) const BASH_INTERPRETER_WRITE_API_PATTERNS: &[&str] = &[
    r"open\s*\(",
    r"writeFile(?:Sync)?\s*\(",
    r"appendFile(?:Sync)?\s*\(",
    r"file_put_contents\s*\(",
    r"fwrite\s*\(",
    r"fputs\s*\(",
    r"unlink\s*\(",
    r"rename\s*\(",
    r"mkdir\s*\(",
    r"rmdir\s*\(",
    r"copy\s*\(",
    r"symlink\s*\(",
    r"link\s*\(",
    r"move_uploaded_file\s*\(",
    r"truncate\s*\(",
    r"touch\s*\(",
    r"\.write\s*\(",
    r"shutil\s*\.\s*(?:copy2?|copyfileobj|copyfile)\s*\(",
    r"os\s*\.\s*symlink\s*\(",
];

/// 원본 `BASH_INTERPRETER_WRITE_API` 소스 (132줄).
pub(super) fn bash_interpreter_write_api_source() -> String {
    format!("(?:{})", BASH_INTERPRETER_WRITE_API_PATTERNS.join("|"))
}

/// 원본 `BASH_INTERPRETER_WRITE_API_EXCLUDING_OPEN` 소스 (133줄).
fn bash_interpreter_write_api_excluding_open_source() -> String {
    format!("(?:{})", BASH_INTERPRETER_WRITE_API_PATTERNS[1..].join("|"))
}

/// 원본 `new RegExp(BASH_INTERPRETER_WRITE_API, "i")`.
pub(super) static BASH_INTERPRETER_WRITE_API_RE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!("(?i){}", bash_interpreter_write_api_source())));

/// 원본 `new RegExp(BASH_INTERPRETER_WRITE_API_EXCLUDING_OPEN, "i")`.
pub(super) static BASH_INTERPRETER_WRITE_API_EXCLUDING_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| re(&format!("(?i){}", bash_interpreter_write_api_excluding_open_source())));

/// 원본 `INTERPRETER_OUTPUT_METHOD_ASSIGNMENT_RE` (134줄; lookahead → fancy).
/// 선두 `^\b`는 원본 그대로 둔다 — `^` 바로 뒤엔 어차피 ASCII 키워드가 와서 의미 차이가 없다.
pub(super) static INTERPRETER_OUTPUT_METHOD_ASSIGNMENT_RE: LazyLock<FRegex> =
    LazyLock::new(|| {
        fre(r#"^\b(?:(?:process|Bun|Deno|sys)(?:\s*\.\s*(?:stdout|stderr)|\s*\[\s*["'`](?:stdout|stderr)["'`]\s*\])|(?:process|Bun|Deno|sys)\s*\[\s*[^\]]+\s*\]\s*(?:\.\s*write|\[\s*["'`]write["'`]\s*\])|(?:(?:globalThis|global)\s*\.\s*)?console)(?:\s*(?:\.\s*[A-Za-z0-9_$]+|\[\s*[^\]]+\s*\]))?\s*(?:\|\|=|&&=|\?\?=|[+\-*/%&|^]?=(?!=|>))"#)
    });

/// 원본 `INTERPRETER_OUTPUT_STREAM_MUTATION_RE` (142줄).
pub(super) static INTERPRETER_OUTPUT_STREAM_MUTATION_RE: LazyLock<Regex> =
    LazyLock::new(|| {
        re(r#"(?-u:\b)(?:Object\s*\.\s*(?:assign|definePropert(?:y|ies))|Reflect\s*\.\s*(?:set|defineProperty))\s*\(\s*(?:process|Bun|Deno|sys)\s*(?:\.\s*(?:stdout|stderr)|\[\s*["'`](?:stdout|stderr)["'`]\s*\])"#)
    });

/// 원본 `INTERPRETER_DYNAMIC_EXECUTION_RE` (149줄).
pub(super) static INTERPRETER_DYNAMIC_EXECUTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?-u:\b)(?:eval|exec|execfile|Function|instance_eval|instance_exec|class_eval|class_exec|module_eval|module_exec|send|public_send|__send__|method_missing|__import__|exec_module|import_module|run_path|run_module|loadstring|dofile|loadfile|load|source|include|include_once|require_once|create_function|call_user_func(?:_array)?|setTimeout|setInterval|runInThisContext|runInNewContext|runInContext|getattr|setattr|__getattr__|__getattribute__|ReflectionClass|ReflectionFunction|ReflectionMethod|invokeMethod|invokeArgs)(?-u:\b)")
});

/// 원본 `INTERPRETER_FILESYSTEM_REQUIRE_RE` (151줄, /i; `\1` 백레퍼런스 → fancy).
pub(super) static INTERPRETER_FILESYSTEM_REQUIRE_RE: LazyLock<FRegex> = LazyLock::new(|| {
    fre(&format!(
        r#"(?i){}(?:require|import|from)\s*(?:\(\s*)?(['"\x60])(?:node:)?(?:fs(?:\/promises)?|fs-extra|graceful-fs|child_process|fileutils|io|lfs)\1(?:\s*\))?"#,
        JS_B
    ))
});

/// 원본 `INTERPRETER_NONLITERAL_REQUIRE_RE` (153줄, /i; lookahead → fancy).
pub(super) static INTERPRETER_NONLITERAL_REQUIRE_RE: LazyLock<FRegex> = LazyLock::new(|| {
    fre(&format!(
        r#"(?i){}require\s*(?:\(\s*(?!['"\x60])|\s+(?!['"\x60]))"#,
        JS_B
    ))
});

/// 원본 `SHELL_DOT_SOURCE_RE` (154줄).
pub(super) static SHELL_DOT_SOURCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?:^|[;&|\n])\s*(?:(?:if|then|do)\s+)?\.\s+(?:["'$`]|[A-Za-z0-9_./~])"#)
});

/// 원본 `NODE_PRELOAD_FLAG_RE`: 스캔되지 않는 모듈을 미리 적재하는 Node/Bun 플래그.
pub(super) static NODE_PRELOAD_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:-r|--require|--import|--loader|--experimental-loader|--preload)(?:=|$)|^-r.")
});

/// 원본 `PYTHON_DYNAMIC_EXECUTION_IDENTIFIER_RE` (156줄).
pub(super) static PYTHON_DYNAMIC_EXECUTION_IDENTIFIER_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(?:exec|eval|execfile|__import__|exec_module|import_module|run_path|run_module|getattr|setattr|__getattr__|__getattribute__)(?-u:\b)")
});

/// 원본 `PYTHON_DYNAMIC_EXECUTION_TOKEN_RE` (158줄).
pub(super) static PYTHON_DYNAMIC_EXECUTION_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?-u:\b)(?:exec|eval|execfile|__import__|exec_module|import_module|run_path|run_module|getattr|setattr|__getattr__|__getattribute__)(?-u:\b)")
});

/// 원본 `JAVASCRIPT_DYNAMIC_EXECUTION_IDENTIFIER_RE` (161줄; lookahead → fancy).
pub(super) static JAVASCRIPT_DYNAMIC_EXECUTION_IDENTIFIER_RE: LazyLock<FRegex> =
    LazyLock::new(|| fre(r"^(?:eval|Function)(?![A-Za-z0-9_$])"));

/// 원본 `BASH_HEREDOC_OPAQUE_INTERPRETER_WRITE_RE` (162줄, /i).
pub(super) static BASH_HEREDOC_OPAQUE_INTERPRETER_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(?:^|[;&|\n])\s*(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?(?:python3?|node|ruby|perl)(?-u:\b)[^;&|\n]*(?:<<[-]?\s*['"]?[A-Za-z0-9_]+['"]?)[\s\S]*{}"#,
        bash_interpreter_write_api_source()
    ))
});

/// 원본 `BASH_DD_OUTPUT_RE` (166줄, /gi).
pub(super) static BASH_DD_OUTPUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)(?:^|[;&|\n])\s*(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|]*\/)?dd(?-u:\b)([^;&|\n]*)",
        BASH_COMMAND_WRAPPER_SOURCE
    ))
});

/// 원본 `BASH_NESTED_SHELL_RE` (171줄, /g).
pub(super) static BASH_NESTED_SHELL_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?:^|[;&|\n])\s*(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?(?:[^\s;&|]*\/)?(?:ba|z|da)?sh\s+(?:-[A-Za-z]+\s+)*-[A-Za-z]*c\s+(?:(')([^']*)'|(")([^"]*)")"#)
});

/// 원본 `BASH_HEREDOC_OPEN_RE` (174줄, /g; lookbehind+lookahead → fancy).
pub(super) static BASH_HEREDOC_OPEN_RE: LazyLock<FRegex> = LazyLock::new(|| {
    fre(r#"(?<!<)<<(?!<)(-?)\s*(?:'([^'\s]+)'|"([^"\s]+)"|(\\)?([A-Za-z_][A-Za-z0-9_.-]*))"#)
});

/// 원본 `HEREDOC_DATA_CONSUMERS` (176줄).
pub(super) static HEREDOC_DATA_CONSUMERS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "cat", "tee", "head", "tail", "wc", "sort", "uniq", "tr", "cut", "grep", "column", "nl",
        "fold", "fmt", "base64", "md5sum", "sha1sum", "sha256sum", "sha512sum", "shasum", "jq", "yq",
    ]
    .into_iter()
    .collect()
});

/// 원본 `HEREDOC_MUTATING_CONSUMERS` (201줄).
pub(super) static HEREDOC_MUTATING_CONSUMERS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| ["patch", "ed", "ex", "sqlite3"].into_iter().collect());

/// 원본 `DATA_CONSUMER_NAMES` (1107줄) = HEREDOC_DATA_CONSUMERS.
pub(super) fn data_consumer_names() -> &'static HashSet<&'static str> {
    &HEREDOC_DATA_CONSUMERS
}

/// 원본 `SHELL_EVALUATED_COMMANDS` (1115줄).
pub(super) static SHELL_EVALUATED_COMMANDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| ["eval", "source", ".", "case"].into_iter().collect());

/// 원본 `SHELL_COMMAND_WRAPPER_WORDS` (1118줄).
pub(super) static SHELL_COMMAND_WRAPPER_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    ["sudo", "builtin", "command", "exec", "nohup", "nice"].into_iter().collect()
});

/// 원본 `SHELL_RESERVED_PREFIX_WORDS` (1121줄).
pub(super) static SHELL_RESERVED_PREFIX_WORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| {
        ["if", "then", "else", "elif", "while", "until", "do", "time", "coproc", "{", "!"]
            .into_iter()
            .collect()
    });

/// 원본 `SHELL_REDIRECTION_TOKEN_RE` (1136줄).
pub(super) static SHELL_REDIRECTION_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[0-9]*[<>]"));

/// 원본 `BASH_SED_COMMAND_RE` (1624줄, /gi).
pub(super) static BASH_SED_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(?:^|[;&|(\n])\s*(?:(?:if|then|else|elif|do|in|while|until)\s+)*(?:!\s+)?(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|()]*\/)?sed(?-u:\b)((?:'[^']*'|"(?:\\.|[^"\\])*"|\\.|[^'";&|()\n\\])*)"#,
        BASH_COMMAND_WRAPPER_SOURCE
    ))
});

/// 원본 `BASH_AWK_COMMAND_RE` (1628줄, /gi).
pub(super) static BASH_AWK_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r#"(?i)(?:^|[;&|(\n])\s*(?:(?:if|then|else|elif|do|in)\s+)*(?:!\s+)?(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|()]*\/)?(?:awk|gawk|mawk|nawk|busybox\s+awk)(?-u:\b)((?:'[^']*'|"(?:\\.|[^"\\])*"|\\.|[^'";&|()\n\\])*)"#,
        BASH_COMMAND_WRAPPER_SOURCE
    ))
});

/// 원본 `SUBSTITUTION_PARSER_MAX_DEPTH` (1414줄).
pub(super) const SUBSTITUTION_PARSER_MAX_DEPTH: usize = 64;

/// 원본 `PY_OS_MUTATORS` (3495줄).
pub(super) static PY_OS_MUTATORS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "remove unlink rename replace rmtree move copy copy2 copyfile symlink link mkdir makedirs rmdir truncate open"
        .split(' ')
        .collect()
});

/// 원본 `TWO_ARG_MUTATORS` (3501줄).
pub(super) static TWO_ARG_MUTATORS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "rename replace move copy copy2 copyfile symlink link renameSync copyFileSync".split(' ').collect()
});

/// 원본 `JS_FS_MUTATORS` (3504줄).
pub(super) static JS_FS_MUTATORS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "writeFileSync writeFile appendFileSync appendFile rmSync unlinkSync renameSync copyFileSync mkdirSync openSync"
        .split(' ')
        .collect()
});

/// 원본 `GITHUB_READ_ONLY_OPS` (github-side-effect.ts 17줄).
pub(super) static GITHUB_READ_ONLY_OPS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "repo_view",
        "search_issues",
        "search_prs",
        "search_code",
        "search_commits",
        "search_repos",
        "run_watch",
    ]
    .into_iter()
    .collect()
});

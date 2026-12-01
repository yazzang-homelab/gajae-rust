//! 제한 역할 에이전트의 bash 허용 접두 판정(원본 `tools/bash-allowed-prefixes.ts`)과
//! `gjc state` argv 분류(원본 `gjc-runtime/state-argv.ts`), 자식 세션 제한 합치기
//! (원본 `task/executor.ts`의 `resolveChildBashRestriction`·`bashPrefixCovers`)를 옮긴 곳이다.
//!
//! 원본은 셸을 직접 분해하지 않는다: 따옴표만 풀고, 셸 결합·치환·확장 문자가 나오면 거절한다.
//! 허용된 명령은 PATH에서 푼 실행 파일과 인용된 인자로 다시 적어(`normalize*` 계열) 스냅샷·접두 없이 돈다.

use gjc_core::BashRestrictionProfile as Profile;
use serde_json::Value;
use std::path::{Path, PathBuf};

// ─── 공개 형식 ───────────────────────────────────────────────

/// 판정 결과(원본 `BashAllowedPrefixesCheck`).
///
/// `workflow` 프로필은 enum 값만 정해져 있고 실제 세션에는 붙지 않는다(원본도 `undefined` 아니면 `read-only`만 본다).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub allowed: bool,
    pub reason: Option<String>,
}

fn allow() -> Check {
    Check { allowed: true, reason: None }
}
fn deny(reason: impl Into<String>) -> Check {
    Check { allowed: false, reason: Some(reason.into()) }
}

/// 제한 `gjc` 명령이 가리킬 수 있는 세션·작업 폴더(원본 `GjcSessionBinding`).
#[derive(Debug, Clone)]
pub struct GjcSessionBinding {
    /// 도구 세션의 id.
    pub session_id: Option<String>,
    /// 세션에 이미 실린 소유자 id(역할 에이전트의 ralplan 쓰기가 쓴다).
    pub credential_session_id: Option<String>,
    /// 세션 작업 폴더. `--worktree-root`는 이 저장소여야 한다.
    pub worktree_root: PathBuf,
    /// 자식 cwd. 상대 `--worktree-root`는 여기서 푼다.
    pub invocation_cwd: PathBuf,
}

/// `check_bash_allowed_prefixes`의 선택 인자(원본 `BashRestrictionOptions`).
#[derive(Debug, Clone, Default)]
pub struct Options<'a> {
    pub profile: Option<Profile>,
    pub binding: Option<&'a GjcSessionBinding>,
}

/// 원본 `GJC_RESTRICTED_ROLE_AGENT_BASH_ENV`(`gjc-runtime/restricted-role-agent-bash.ts`).
pub const GJC_RESTRICTED_ROLE_AGENT_BASH_ENV: &str = "GJC_RESTRICTED_ROLE_AGENT_BASH";
/// 원본 `GJC_RALPLAN_ARTIFACT_ENV`: 제한 세션이 유일하게 넘길 수 있는 bash env 덮어쓰기.
pub const GJC_RALPLAN_ARTIFACT_ENV: &str = "GJC_RALPLAN_ARTIFACT";
/// 원본 `READ_ONLY_BASH_ENV`: read-only 프로필의 명령에 얹는 빈 환경(ripgrep·grep의 설정 주입을 막는다).
pub const READ_ONLY_BASH_ENV: &[(&str, &str)] = &[("GREP_OPTIONS", ""), ("GREP_COLOR", ""), ("GREP_COLORS", ""), ("RIPGREP_CONFIG_PATH", "")];

/// 원본 `CHILD_BASH_EMPTY_OVERLAP_PREFIX`: 승인된 명령 어가 아니다. read-only 프로필과 짝지어 인용 형태도 거절된다.
const CHILD_BASH_EMPTY_OVERLAP_PREFIX: &str = ";";

// ─── 셸 단어 분해(원본 `parseShellWords`) ─────────────────────

fn is_shell_control(c: char) -> bool {
    matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')')
}
fn is_unsafe_expansion(c: char) -> bool {
    matches!(c, '$' | '*' | '?' | '[' | ']' | '{' | '}')
}
/// JS `\s`: 유니코드 공백 + BOM.
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}
/// 원본 `ASSIGNMENT_NAME_PATTERN`: `/^[A-Za-z_][A-Za-z0-9_]*\+?$/`.
fn is_assignment_name(word: &str) -> bool {
    let head = word.strip_suffix('+').unwrap_or(word);
    let mut chars = head.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct Parsed {
    words: Vec<String>,
    reason: Option<String>,
}

/// 따옴표를 풀어 단어로 나눈다. 셸이 의미를 바꾸는 문자(결합·치환·확장·백슬래시·개행)가 나오면
/// `reason`과 함께 거절한다. `~`는 bash가 실제로 펼치는 위치(단어 시작, 대입어의 `=` 처음 뒤·`:` 뒤)만 거절한다.
fn parse_shell_words(command: &str) -> Parsed {
    let chars: Vec<char> = command.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut word_started = false;
    // 토큰 하나의 물결 확장 상태(원본 주석): `assignment_name_candidate`는 첫 인용 없는 `=` 전까지 대입명 후보가
    // 살아 있는가, `saw_assignment_equals`는 이 토큰이 대입어인가, `tilde_expandable`은 지금 위치의 `~`가 펼쳐지는가.
    let mut assignment_name_candidate = true;
    let mut saw_assignment_equals = false;
    let mut tilde_expandable = false;

    for index in 0..chars.len() {
        let c = chars[index];
        let next = chars.get(index + 1).copied();

        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                current.push(c);
            }
            continue;
        }
        if quote == Some('"') {
            if c == '"' {
                quote = None;
                continue;
            }
            if c == '`' || (c == '$' && next == Some('(')) {
                return Parsed { words, reason: Some("command substitution is not allowed in restricted bash commands".into()) };
            }
            if c == '$' {
                return Parsed { words, reason: Some("shell expansion character '$' is not allowed in restricted bash commands".into()) };
            }
            if c == '\\' {
                return Parsed { words, reason: Some("backslash escapes are not allowed in restricted bash commands".into()) };
            }
            current.push(c);
            continue;
        }

        if c == '\'' || c == '"' {
            quote = Some(c);
            word_started = true;
            if !saw_assignment_equals {
                assignment_name_candidate = false;
            }
            tilde_expandable = false;
            continue;
        }
        if c == '`' || (c == '$' && next == Some('(')) {
            return Parsed { words, reason: Some("command substitution is not allowed in restricted bash commands".into()) };
        }
        if c == '\n' || c == '\r' {
            return Parsed { words, reason: Some("multiple shell commands are not allowed in restricted bash mode".into()) };
        }
        if is_shell_control(c) {
            return Parsed { words, reason: Some(format!(
                "shell control operator '{c}' is not allowed in restricted bash commands; send one simple command per bash call (no chaining, pipes, or redirects) and pass the directory as `cwd` instead of `cd … &&`"
            )) };
        }
        if is_unsafe_expansion(c) {
            return Parsed { words, reason: Some(format!("shell expansion character '{c}' is not allowed in restricted bash commands")) };
        }
        // 물결 확장은 위치에 따른다: 단어 시작, 또는 대입어 값의 첫 `=`·`:` 바로 뒤만 펼쳐진다.
        // 그 밖의 `~`(예: git 개정 `HEAD~1`)는 리터럴이다.
        if c == '~' && (!word_started || tilde_expandable) {
            return Parsed { words, reason: Some("shell expansion character '~' is not allowed in restricted bash commands".into()) };
        }
        if is_js_space(c) {
            if word_started {
                words.push(std::mem::take(&mut current));
                word_started = false;
            }
            assignment_name_candidate = true;
            saw_assignment_equals = false;
            tilde_expandable = false;
            continue;
        }
        if c == '\\' {
            return Parsed { words, reason: Some("backslash escapes are not allowed in restricted bash commands".into()) };
        }
        if c == '=' && !saw_assignment_equals {
            // 첫 인용 없는 `=` 앞의 평범한 대입명만 이 토큰을 대입어로 만든다(`name=value`·`name+=value`).
            if assignment_name_candidate && is_assignment_name(&current) {
                saw_assignment_equals = true;
                tilde_expandable = true;
            } else {
                assignment_name_candidate = false;
                tilde_expandable = false;
            }
        } else {
            tilde_expandable = c == ':' && saw_assignment_equals;
        }
        current.push(c);
        word_started = true;
    }
    if quote.is_some() {
        return Parsed { words, reason: Some("unterminated quote in restricted bash command".into()) };
    }
    if word_started {
        words.push(current);
    }
    Parsed { words, reason: None }
}

fn prefix_words(prefix: &str) -> Vec<String> {
    prefix.split_whitespace().map(str::to_string).collect()
}

/// 원본 `wordsStartWith`: 접두의 단어가 명령 단어의 앞부분과 글자 그대로 같다.
fn words_start_with(words: &[String], prefix: &[String]) -> bool {
    !prefix.is_empty() && words.len() >= prefix.len() && prefix.iter().enumerate().all(|(i, w)| words[i] == *w)
}

/// 원본 `bashPrefixCovers`(task/executor.ts): `specific`이 매치하는 모든 명령을 `broader`도 매치한다.
pub fn bash_prefix_covers(broader: &str, specific: &str) -> bool {
    let left = prefix_words(broader);
    let right = prefix_words(specific);
    !left.is_empty() && left.len() <= right.len() && left.iter().enumerate().all(|(i, w)| *w == right[i])
}

/// 원본 `normalizedBashPrefixes`: trim·빈 것 제거·중복 제거.
pub fn normalized_bash_prefixes(prefixes: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for prefix in prefixes {
        let trimmed = prefix.trim();
        if trimmed.is_empty() || unique.iter().any(|u| u == trimmed) {
            continue;
        }
        unique.push(trimmed.to_string());
    }
    unique
}

// ─── `gjc state` argv 분류(원본 `gjc-runtime/state-argv.ts`) ──

/// 원본 `STATE_ACTION_NAMES`.
const STATE_ACTION_NAMES: &[&str] = &["read", "write", "clear", "contract", "approve-execution", "handoff", "graph", "prune", "gc", "migrate", "status", "doctor"];
/// 원본 `STATE_FLAGS_WITH_VALUES`.
const STATE_FLAGS_WITH_VALUES: &[&str] = &[
    "--input",
    "--mode",
    "--session-id",
    "--thread-id",
    "--turn-id",
    "--to",
    "--skill",
    "--format",
    "--older-than",
    "--status",
    "--fields",
    "--since",
    "--limit",
];
/// 원본 `STATE_BOOLEAN_FLAGS`.
const STATE_BOOLEAN_FLAGS: &[&str] = &["--json", "--replace", "--hard", "--dry-run", "--migrate", "--compact", "--history", "--force"];
/// 원본 `CANONICAL_GJC_WORKFLOW_SKILLS`.
const CANONICAL_SKILLS: &[&str] = &["deep-interview", "ralplan", "ultragoal", "autoresearch"];

/// 워크플로 선언 인자(원본 `TypedArgSpec`의 `name`·`type`·`appliesToVerbs`만 — arities 계산에 필요한 몫).
struct TypedArg {
    name: &'static str,
    boolean: bool,
    /// `None`이면 모든 동사에 걸린다(planned 인자).
    verbs: Option<&'static [&'static str]>,
}

/// 원본 `COMMON_TYPED_ARGS`(`workflow-manifest.ts`).
const COMMON_TYPED_ARGS: &[TypedArg] = &[
    TypedArg { name: "input", boolean: false, verbs: Some(&["write", "api"]) },
    TypedArg { name: "mode", boolean: false, verbs: Some(&["read", "write", "clear", "contract", "handoff", "doctor"]) },
    TypedArg {
        name: "session-id",
        boolean: false,
        verbs: Some(&["read", "write", "clear", "contract", "handoff", "doctor", "kickoff", "write-spec", "write-artifact", "stage", "check", "apply", "discard"]),
    },
    TypedArg { name: "thread-id", boolean: false, verbs: Some(&["write", "clear", "handoff"]) },
    TypedArg { name: "turn-id", boolean: false, verbs: Some(&["write", "clear", "handoff"]) },
    TypedArg { name: "to", boolean: false, verbs: Some(&["handoff"]) },
    TypedArg { name: "replace", boolean: true, verbs: Some(&["write"]) },
    TypedArg { name: "force", boolean: true, verbs: Some(&["write", "clear", "handoff"]) },
    TypedArg { name: "skill", boolean: false, verbs: Some(&["doctor"]) },
    TypedArg { name: "json", boolean: true, verbs: Some(&["doctor"]) },
];

/// 스킬별 선언 인자(원본 `manifest()`가 `appliesToVerbs`를 지원 동사로 거르고 빈 것을 버린 뒤의 목록).
/// 첫 칸은 지원 동사 집합(`supportedVerbs`에 `api`가 더해진다)과 `commonTypedArgs` 덮어쓰기다.
struct SkillManifest {
    common: &'static [TypedArg],
    extra: &'static [TypedArg],
}

const DEEP_INTERVIEW_TYPED_ARGS: &[TypedArg] = &[
    TypedArg { name: "quick", boolean: true, verbs: Some(&["kickoff"]) },
    TypedArg { name: "standard", boolean: true, verbs: Some(&["kickoff"]) },
    TypedArg { name: "deep", boolean: true, verbs: Some(&["kickoff"]) },
    TypedArg { name: "trace", boolean: true, verbs: Some(&["kickoff"]) },
    TypedArg { name: "threshold", boolean: false, verbs: Some(&["kickoff"]) },
    TypedArg { name: "threshold-source", boolean: false, verbs: Some(&["kickoff"]) },
    TypedArg { name: "stage", boolean: false, verbs: Some(&["write-spec"]) },
    TypedArg { name: "slug", boolean: false, verbs: Some(&["write-spec"]) },
    TypedArg { name: "slug", boolean: false, verbs: Some(&["crystallize"]) },
    TypedArg { name: "spec", boolean: false, verbs: Some(&["write-spec"]) },
    TypedArg { name: "handoff", boolean: false, verbs: Some(&["write-spec"]) },
    TypedArg { name: "deliberate", boolean: true, verbs: Some(&["write-spec"]) },
    TypedArg { name: "force", boolean: true, verbs: Some(&["write-spec"]) },
    TypedArg {
        name: "json",
        boolean: true,
        verbs: Some(&["kickoff", "write-spec", "crystallize", "stage", "check", "apply", "discard", "read", "write", "clear", "handoff", "approve-execution"]),
    },
    TypedArg { name: "input", boolean: false, verbs: Some(&["api"]) },
    TypedArg { name: "input", boolean: false, verbs: Some(&["write", "stage", "crystallize"]) },
    TypedArg { name: "mode", boolean: false, verbs: Some(&["approve-execution"]) },
    TypedArg { name: "session-id", boolean: false, verbs: Some(&["crystallize", "approve-execution"]) },
    TypedArg { name: "reset", boolean: true, verbs: Some(&["write"]) },
    TypedArg { name: "for", boolean: false, verbs: Some(&["stage"]) },
    TypedArg { name: "args", boolean: false, verbs: None },
    TypedArg { name: "metadata-json", boolean: false, verbs: None },
];

const RALPLAN_TYPED_ARGS: &[TypedArg] = &[
    TypedArg { name: "interactive", boolean: true, verbs: Some(&["kickoff"]) },
    TypedArg { name: "deliberate", boolean: true, verbs: Some(&["kickoff"]) },
    TypedArg { name: "architect", boolean: false, verbs: Some(&["kickoff"]) },
    TypedArg { name: "critic", boolean: false, verbs: Some(&["kickoff"]) },
    TypedArg { name: "json", boolean: true, verbs: Some(&["kickoff", "write-artifact"]) },
    TypedArg { name: "stage", boolean: false, verbs: Some(&["write-artifact"]) },
    TypedArg { name: "stage_n", boolean: false, verbs: Some(&["write-artifact"]) },
    TypedArg { name: "artifact", boolean: false, verbs: Some(&["write-artifact"]) },
    TypedArg { name: "run-id", boolean: false, verbs: Some(&["write-artifact"]) },
    TypedArg { name: "args", boolean: false, verbs: None },
    TypedArg { name: "metadata-json", boolean: false, verbs: None },
];

const ULTRAGOAL_TYPED_ARGS: &[TypedArg] = &[
    TypedArg { name: "brief", boolean: false, verbs: Some(&["create-goals"]) },
    TypedArg { name: "brief-file", boolean: false, verbs: Some(&["create-goals"]) },
    TypedArg { name: "from-stdin", boolean: true, verbs: Some(&["create-goals"]) },
    TypedArg { name: "gjc-goal-mode", boolean: false, verbs: Some(&["create-goals"]) },
    TypedArg { name: "validation-batch-json", boolean: false, verbs: Some(&["create-goals"]) },
    TypedArg { name: "retry-failed", boolean: true, verbs: Some(&["complete-goals"]) },
    TypedArg { name: "goal-id", boolean: false, verbs: Some(&["checkpoint", "record-review-blockers"]) },
    TypedArg { name: "status", boolean: false, verbs: Some(&["checkpoint"]) },
    TypedArg {
        name: "evidence",
        boolean: false,
        verbs: Some(&["checkpoint", "record-review-blockers", "steer", "classify-blocker", "record-critic-verdict", "record-critic-gate-override", "quality-gate"]),
    },
    TypedArg { name: "terminus", boolean: false, verbs: Some(&["record-critic-verdict"]) },
    TypedArg { name: "verdict", boolean: false, verbs: Some(&["record-critic-verdict"]) },
    TypedArg { name: "blockers-json", boolean: false, verbs: Some(&["record-critic-verdict"]) },
    TypedArg { name: "goal-id", boolean: false, verbs: Some(&["record-critic-verdict"]) },
    TypedArg { name: "classification-event-id", boolean: false, verbs: Some(&["record-critic-verdict"]) },
    TypedArg { name: "target-repo", boolean: false, verbs: Some(&["succession"]) },
    TypedArg { name: "goal-id", boolean: false, verbs: Some(&["succession"]) },
    TypedArg { name: "authorize", boolean: false, verbs: Some(&["succession"]) },
    TypedArg { name: "authorized-by", boolean: false, verbs: Some(&["succession"]) },
    TypedArg { name: "offer", boolean: false, verbs: Some(&["succession"]) },
    TypedArg { name: "gjc-goal-mode", boolean: false, verbs: Some(&["succession"]) },
    TypedArg { name: "quality-gate-json", boolean: false, verbs: Some(&["checkpoint", "quality-gate"]) },
    TypedArg { name: "goal-id", boolean: false, verbs: Some(&["quality-gate"]) },
    TypedArg { name: "goal-id", boolean: false, verbs: Some(&["steer"]) },
    TypedArg { name: "goal-id", boolean: false, verbs: Some(&["classify-blocker"]) },
    TypedArg { name: "classification", boolean: false, verbs: Some(&["classify-blocker"]) },
    TypedArg { name: "kind", boolean: false, verbs: Some(&["steer"]) },
    TypedArg { name: "title", boolean: false, verbs: Some(&["record-review-blockers", "steer"]) },
    TypedArg { name: "objective", boolean: false, verbs: Some(&["record-review-blockers", "steer"]) },
    TypedArg { name: "rationale", boolean: false, verbs: Some(&["steer"]) },
    TypedArg { name: "replacements-json", boolean: false, verbs: Some(&["steer"]) },
    TypedArg { name: "order-json", boolean: false, verbs: Some(&["steer"]) },
    TypedArg { name: "pr", boolean: false, verbs: Some(&["review"]) },
    TypedArg { name: "branch", boolean: false, verbs: Some(&["review"]) },
    TypedArg { name: "spec", boolean: false, verbs: Some(&["review"]) },
    TypedArg { name: "executor-qa-json", boolean: false, verbs: Some(&["review"]) },
    TypedArg { name: "mode", boolean: false, verbs: Some(&["review"]) },
    TypedArg {
        name: "json",
        boolean: true,
        verbs: Some(&["status", "create-goals", "complete-goals", "review", "checkpoint", "record-review-blockers", "steer", "classify-blocker", "record-critic-verdict", "record-critic-gate-override", "succession"]),
    },
    TypedArg { name: "directive-json", boolean: false, verbs: Some(&["steer"]) },
    TypedArg { name: "args", boolean: false, verbs: None },
    TypedArg { name: "metadata-json", boolean: false, verbs: None },
];

const AUTORESEARCH_TYPED_ARGS: &[TypedArg] = &[
    TypedArg { name: "spec", boolean: false, verbs: Some(&["intake"]) },
    TypedArg { name: "goal", boolean: false, verbs: Some(&["write"]) },
    TypedArg { name: "mode", boolean: false, verbs: Some(&["write"]) },
    TypedArg { name: "json", boolean: true, verbs: Some(&["read", "write", "clear", "intake", "handoff"]) },
    TypedArg { name: "args", boolean: false, verbs: None },
    TypedArg { name: "metadata-json", boolean: false, verbs: None },
];

/// `deep-interview`는 `commonTypedArgs`에서 `input`을 뺀다(원본 manifest).
const DEEP_INTERVIEW_COMMON: &[TypedArg] = &[
    TypedArg { name: "mode", boolean: false, verbs: Some(&["read", "write", "clear", "contract", "handoff", "doctor"]) },
    TypedArg {
        name: "session-id",
        boolean: false,
        verbs: Some(&["read", "write", "clear", "contract", "handoff", "doctor", "kickoff", "write-spec", "write-artifact", "stage", "check", "apply", "discard"]),
    },
    TypedArg { name: "thread-id", boolean: false, verbs: Some(&["write", "clear", "handoff"]) },
    TypedArg { name: "turn-id", boolean: false, verbs: Some(&["write", "clear", "handoff"]) },
    TypedArg { name: "to", boolean: false, verbs: Some(&["handoff"]) },
    TypedArg { name: "replace", boolean: true, verbs: Some(&["write"]) },
    TypedArg { name: "force", boolean: true, verbs: Some(&["write", "clear", "handoff"]) },
    TypedArg { name: "skill", boolean: false, verbs: Some(&["doctor"]) },
    TypedArg { name: "json", boolean: true, verbs: Some(&["doctor"]) },
];

/// 원본 `typedArgsFor(skill, verb)`: 스킬의 선언 인자 가운데 그 동사에 걸리는 것.
fn typed_args_for<'a>(skill: &str, verb: &str, out: &mut Vec<&'a TypedArg>)
where
    'static: 'a,
{
    let manifest = match skill {
        "deep-interview" => SkillManifest { common: DEEP_INTERVIEW_COMMON, extra: DEEP_INTERVIEW_TYPED_ARGS },
        "ralplan" => SkillManifest { common: COMMON_TYPED_ARGS, extra: RALPLAN_TYPED_ARGS },
        "ultragoal" => SkillManifest { common: COMMON_TYPED_ARGS, extra: ULTRAGOAL_TYPED_ARGS },
        "autoresearch" => SkillManifest { common: COMMON_TYPED_ARGS, extra: AUTORESEARCH_TYPED_ARGS },
        _ => return,
    };
    for arg in manifest.common.iter().chain(manifest.extra.iter()) {
        if arg.verbs.is_none_or(|verbs| verbs.contains(&verb)) {
            out.push(arg);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    Boolean,
    Value,
}

#[derive(Debug)]
#[allow(dead_code)]
struct FlagOcc {
    name: String,
    index: usize,
    value: Option<String>,
    arity: Arity,
    form_attached: bool,
    malformed: bool,
}

/// 원본 `StateSelectorCandidate`. `index`는 argv 위치, 없으면 -1.
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct Selector {
    value: Option<String>,
    index: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Empty,
    Inline,
    File,
    Invalid,
}

#[derive(Debug)]
#[allow(dead_code)]
struct InputClass {
    index: usize,
    raw: String,
    kind: InputKind,
    /// `inline`일 때 `input.mode`·`input.skill` 선택자 두 개.
    selectors: Vec<Selector>,
}

/// 원본 `StateArgvClassification`에서 이 게이트가 쓰는 몫.
pub struct StateArgv {
    pub argv: Vec<String>,
    pub action: String,
    pub effective_action: String,
    positionals: Vec<String>,
    flags: Vec<FlagOcc>,
    unknown_flags: Vec<String>,
    inputs: Vec<InputClass>,
    runtime_selector_candidates: Vec<Selector>,
    selector_candidates: Vec<Selector>,
}

fn normalized_flag_name(arg: &str) -> Option<String> {
    if !arg.starts_with("--") {
        return None;
    }
    Some(arg.split_once('=').map_or(arg, |(name, _)| name).to_string())
}

fn normalized_selector(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `parseRuntimePositionals`: 값을 먹는 플래그 뒤의 인자는 건너뛰고 `-`로 시작하지 않는 것만 위치 인자다.
fn runtime_positionals(argv: &[String]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for (index, arg) in argv.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if STATE_FLAGS_WITH_VALUES.contains(&arg.as_str()) {
            skip_next = true;
            continue;
        }
        if !arg.starts_with('-') {
            out.push((arg.clone(), index));
        }
    }
    out
}

/// 원본 `parseAction`.
fn parse_action(positionals: &[(String, usize)]) -> (String, Option<String>, i64) {
    // JS `first?.value` truthy: 인용으로 만든 빈 위치 인자("")는 없는 것으로 본다.
    let first = positionals.first().filter(|p| !p.0.is_empty());
    let second = positionals.get(1).filter(|p| !p.0.is_empty());
    if let Some(first) = first
        && STATE_ACTION_NAMES.contains(&first.0.as_str())
    {
        return (first.0.clone(), second.map(|s| s.0.clone()), second.map_or(-1, |s| s.1 as i64));
    }
    if let (Some(first), Some(second)) = (first, second)
        && STATE_ACTION_NAMES.contains(&second.0.as_str())
    {
        return (second.0.clone(), Some(first.0.clone()), first.1 as i64);
    }
    if let Some(first) = first
        && second.is_none()
    {
        return ("read".into(), Some(first.0.clone()), first.1 as i64);
    }
    ("read".into(), None, -1)
}

/// 원본 `stateFlagArities`: 공통 플래그 arities + 매니페스트 선언 인자(정본 스킬이면 그것만, 아니면 전부).
fn state_flag_arities(action: &str, positional_skill: Option<&str>) -> std::collections::HashMap<String, Arity> {
    let mut arities: std::collections::HashMap<String, Arity> = std::collections::HashMap::new();
    for flag in STATE_FLAGS_WITH_VALUES {
        arities.insert((*flag).to_string(), Arity::Value);
    }
    for flag in STATE_BOOLEAN_FLAGS {
        arities.insert((*flag).to_string(), Arity::Boolean);
    }
    let skills: Vec<&str> = match positional_skill.filter(|s| CANONICAL_SKILLS.contains(s)) {
        Some(skill) => vec![skill],
        None => CANONICAL_SKILLS.to_vec(),
    };
    let mut args: Vec<&TypedArg> = Vec::new();
    for skill in skills {
        typed_args_for(skill, action, &mut args);
    }
    for arg in args {
        let name = format!("--{}", arg.name);
        arities.entry(name).or_insert(if arg.boolean { Arity::Boolean } else { Arity::Value });
    }
    arities
}

/// 원본 `classifyInput`.
fn classify_input(index: usize, value: Option<&str>) -> InputClass {
    let raw = value.unwrap_or("").to_string();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return InputClass { index, raw, kind: InputKind::Empty, selectors: Vec::new() };
    }
    if trimmed.starts_with('@') {
        return InputClass { index, raw, kind: InputKind::File, selectors: Vec::new() };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(payload) if payload.is_object() => InputClass {
            index,
            raw,
            kind: InputKind::Inline,
            selectors: vec![
                Selector { value: normalized_selector(payload.get("mode")), index: index as i64 },
                Selector { value: normalized_selector(payload.get("skill")), index: index as i64 },
            ],
        },
        _ => InputClass { index, raw, kind: InputKind::Invalid, selectors: Vec::new() },
    }
}

/// 원본 `classifyStateArgv`.
pub fn classify_state_argv(argv: &[String]) -> StateArgv {
    let argv: Vec<String> = argv.to_vec();
    let positional_entries = runtime_positionals(&argv);
    let positionals: Vec<String> = positional_entries.iter().map(|(v, _)| v.clone()).collect();
    let (action, positional_skill, positional_skill_index) = parse_action(&positional_entries);
    let arities = state_flag_arities(&action, positional_skill.as_deref());
    let mut flags: Vec<FlagOcc> = Vec::new();
    let mut unknown_flags: Vec<String> = Vec::new();
    for (index, arg) in argv.iter().enumerate() {
        let Some(name) = normalized_flag_name(arg) else { continue };
        let Some(arity) = arities.get(&name).copied() else {
            unknown_flags.push(name);
            continue;
        };
        if *arg != name {
            flags.push(FlagOcc { name: name.clone(), index, value: Some(arg[name.len() + 1..].to_string()), arity, form_attached: true, malformed: true });
            continue;
        }
        if arity == Arity::Boolean {
            flags.push(FlagOcc { name, index, value: None, arity, form_attached: false, malformed: false });
            continue;
        }
        let value = argv.get(index + 1).cloned();
        flags.push(FlagOcc { name, index, malformed: value.as_deref().is_none_or(|v| v.starts_with("--")), value, arity, form_attached: false });
    }
    let effective_action = if action == "read" && argv.iter().any(|a| a == "--migrate") { "migrate".to_string() } else { action.clone() };

    let mode_flags: Vec<&FlagOcc> = flags.iter().filter(|f| f.name == "--mode" && !f.form_attached).collect();
    let input_flags: Vec<&FlagOcc> = flags.iter().filter(|f| f.name == "--input" && !f.form_attached).collect();
    let inputs: Vec<InputClass> = input_flags.iter().map(|f| classify_input(f.index, f.value.as_deref())).collect();
    let positional_candidate = Selector { value: positional_skill.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string), index: positional_skill_index };
    let mode_candidates = mode_flags.iter().map(|f| Selector {
        value: f.value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        index: f.index as i64,
    });
    let mut selector_candidates = vec![positional_candidate.clone()];
    selector_candidates.extend(mode_candidates);
    selector_candidates.extend(inputs.iter().flat_map(|i| i.selectors.iter().cloned()));

    let first_mode_index = argv.iter().position(|a| a == "--mode");
    let first_mode_candidate = Selector {
        value: first_mode_index.and_then(|i| argv.get(i + 1)).map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string),
        index: first_mode_index.map_or(-1, |i| i as i64),
    };
    let first_input_index = argv.iter().position(|a| a == "--input");
    let first_input = first_input_index.map(|i| classify_input(i, argv.get(i + 1).map(String::as_str)));
    let mut runtime_selector_candidates = vec![first_mode_candidate, positional_candidate];
    if let Some(input) = &first_input {
        runtime_selector_candidates.extend(input.selectors.iter().cloned());
    }
    StateArgv { argv, action, effective_action, positionals, flags, unknown_flags, inputs, runtime_selector_candidates, selector_candidates }
}

// ─── `gjc state` 게이트(원본 `classifyStateAction` 등) ──────────

/// 원본 `ALLOWED_STATE_ACTIONS`.
const ALLOWED_STATE_ACTIONS: &[&str] = &["read", "write", "contract"];

fn malformed_state_shape() -> StateActionClass {
    StateActionClass { parsed: None, reason: Some("restricted role-agent bash only allows documented `gjc state` action shapes".into()) }
}

struct StateActionClass {
    parsed: Option<(String, String)>,
    reason: Option<String>,
}

/// 원본 `hasDocumentedStatePositionals`.
fn has_documented_state_positionals(c: &StateArgv) -> bool {
    // JS truthy: 빈 문자열 위치 인자는 없는 것으로 본다.
    let first = c.positionals.first().map(String::as_str).filter(|s| !s.is_empty());
    let second = c.positionals.get(1).map(String::as_str).filter(|s| !s.is_empty());
    if c.positionals.get(2).is_some_and(|t| !t.is_empty()) {
        return false;
    }
    if second.is_none() {
        return true;
    }
    first.is_some_and(|f| STATE_ACTION_NAMES.contains(&f)) || second.is_some_and(|s| STATE_ACTION_NAMES.contains(&s))
}

/// 원본 `classifyStateAction`.
fn classify_state_action(words: &[String]) -> StateActionClass {
    let c = classify_state_argv(&words[2.min(words.len())..]);
    if !c.unknown_flags.is_empty() || c.flags.iter().any(|f| f.malformed) || !has_documented_state_positionals(&c) {
        return malformed_state_shape();
    }
    let mode_count = c.flags.iter().filter(|f| f.name == "--mode").count();
    let input_count = c.flags.iter().filter(|f| f.name == "--input").count();
    if mode_count > 1 || input_count > 1 {
        return StateActionClass { parsed: None, reason: Some("restricted role-agent bash rejects repeated or conflicting `gjc state` target selectors".into()) };
    }
    if c.inputs.iter().any(|i| i.kind == InputKind::File) {
        return StateActionClass { parsed: None, reason: Some("restricted role-agent bash does not allow file-backed `gjc state --input` values".into()) };
    }
    if c.inputs.iter().any(|i| i.kind == InputKind::Invalid) {
        return malformed_state_shape();
    }
    let runtime_target = c.runtime_selector_candidates.iter().find_map(|s| s.value.clone());
    let supplied: Vec<String> = c.selector_candidates.iter().filter_map(|s| s.value.clone()).collect();
    let distinct: std::collections::HashSet<&String> = supplied.iter().collect();
    if distinct.len() > 1 || runtime_target.as_ref().is_some_and(|rt| supplied.iter().any(|t| t != rt)) {
        return StateActionClass {
            parsed: None,
            reason: Some("restricted role-agent bash rejects conflicting `gjc state` selectors that disagree with runtime precedence".into()),
        };
    }
    match runtime_target.filter(|t| CANONICAL_SKILLS.contains(&t.as_str())) {
        None => StateActionClass { parsed: None, reason: Some("restricted role-agent bash requires a canonical workflow skill for `gjc state` commands".into()) },
        Some(target) => StateActionClass { parsed: Some((c.effective_action, target)), reason: None },
    }
}

// ─── 읽기 전용 명령 검사(원본 `validateReadOnlyCommand` 등) ─────

const READ_ONLY_COMMANDS: &[&str] = &["grep", "rg", "tree", "ls", "pwd", "wc", "du", "file", "stat"];
const GIT_DIFF_FAMILY_SUBCOMMANDS: &[&str] = &["blame", "diff", "log", "show"];

/// 원본 `optionWords`: 두 번째 단어부터 `--` 전까지.
fn option_words(words: &[String]) -> Vec<&str> {
    words.iter().skip(1).take_while(|w| w.as_str() != "--").map(String::as_str).collect()
}

fn is_long_option(word: &str, option: &str) -> bool {
    word == option || word.starts_with(&format!("{option}="))
}

/// 원본 `fileCompilesMagic`.
fn file_compiles_magic(words: &[String]) -> bool {
    const VALUE_OPTIONS: &[&str] = &["--exclude", "--exclude-quiet", "--files-from", "--separator", "--magic-file", "--parameter"];
    let mut index = 1;
    while index < words.len() {
        let word = &words[index];
        if word == "--" {
            break;
        }
        if word.starts_with("--") {
            let name = word.split_once('=').map_or(word.as_str(), |(n, _)| n);
            if name.len() > 2 && "--compile".starts_with(name) {
                return true;
            }
            if !word.contains('=') && VALUE_OPTIONS.iter().any(|o| name.len() > 2 && o.starts_with(name)) {
                index += 1;
            }
        } else if word.starts_with('-') {
            for (offset, flag) in word.char_indices().skip(1) {
                let _ = offset;
                if flag == 'C' {
                    return true;
                }
                // 인자를 요구하는 플래그는 묶음의 나머지나 다음 단어(`--`여도)를 먹는다.
                if "eFfmMP".contains(flag) {
                    if word.ends_with(flag) {
                        index += 1;
                    }
                    break;
                }
            }
        }
        index += 1;
    }
    false
}

fn has_short_option(word: &str, option: char) -> bool {
    word.starts_with('-') && !word.starts_with("--") && word[1..].contains(option)
}

/// 원본 `gitOptionName`·`gitEnablesExternalHelper`(켜는 형태만; `--no-ext-diff`·`--no-textconv`는 허용).
fn git_enables_external_helper(word: &str) -> bool {
    if !word.starts_with("--") {
        return false;
    }
    let name = word.split_once('=').map_or(word, |(n, _)| n);
    name == "--ext-diff" || name == "--textconv"
}

/// 원본 `rejectGitHostAccess`.
fn reject_git_host_access(words: &[String]) -> Option<Check> {
    if words.first().map(String::as_str) != Some("git") {
        return None;
    }
    for option in option_words(words) {
        if is_long_option(option, "--output") || is_long_option(option, "--no-index") {
            return Some(deny("restricted bash does not allow git --output or --no-index"));
        }
        if git_enables_external_helper(option) {
            return Some(deny("restricted bash does not allow git external diff or textconv helpers"));
        }
    }
    None
}

/// 원본 `validateReadOnlyCommand`.
fn validate_read_only_command(words: &[String]) -> Check {
    let Some(command) = words.first() else {
        return deny("read-only bash only allows approved inspection commands");
    };
    if !READ_ONLY_COMMANDS.contains(&command.as_str()) {
        return deny("read-only bash only allows approved inspection commands");
    }
    let options = option_words(words);
    if command == "rg" {
        for option in &options {
            if is_long_option(option, "--pre") || is_long_option(option, "--pre-glob") {
                return deny("read-only bash does not allow ripgrep preprocessors");
            }
            if is_long_option(option, "--hostname-bin") {
                return deny("read-only bash does not allow ripgrep hostname commands");
            }
            if is_long_option(option, "--search-zip") || has_short_option(option, 'z') {
                return deny("read-only bash does not allow ripgrep compressed-file subprocesses");
            }
        }
    }
    if command == "tree" {
        for option in &options {
            if is_long_option(option, "--output") || has_short_option(option, 'o') {
                return deny("read-only bash does not allow tree output-file writes");
            }
        }
    }
    if command == "file" && file_compiles_magic(words) {
        return deny("read-only bash does not allow file magic compilation");
    }
    if let Some(git_write) = reject_git_host_access(words) {
        return git_write;
    }
    allow()
}

// ─── gjc 세션·저장소 바인딩(원본 `rejectUnboundGjcCommand` 등) ──

const GJC_SESSION_BIND_REASON: &str = "restricted role-agent bash binds gjc to the current session";
const GJC_WORKTREE_BIND_REASON: &str = "restricted role-agent bash binds gjc --worktree-root to the current repository";

/// 원본 `separateFlagValues`: `flag` 단어 바로 뒤의 인자를 모두 모은다.
fn separate_flag_values<'a>(words: &'a [String], flag: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    let mut index = 0;
    while index < words.len() {
        if words[index] == flag {
            values.push(words.get(index + 1).map_or("", String::as_str));
            index += 1;
        }
        index += 1;
    }
    values
}

fn bound_session_ids(binding: &GjcSessionBinding) -> std::collections::HashSet<String> {
    [binding.session_id.as_deref(), binding.credential_session_id.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 원본 `inlineStateSessionIds`: `gjc state … --input` 인라인 JSON의 `session_id`.
fn inline_state_session_ids(words: &[String]) -> Vec<String> {
    if words.get(1).map(String::as_str) != Some("state") {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for input in &classify_state_argv(&words[2.min(words.len())..]).inputs {
        if input.kind != InputKind::Inline {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<Value>(input.raw.trim()) else { continue };
        if let Some(session_id) = payload.get("session_id").and_then(Value::as_str) {
            ids.push(session_id.to_string());
        }
    }
    ids
}

/// 원본 `gitCommonDir`. 프로젝트 `.env` 추적은 이 재구현에 없어 과정 환경을 그대로 넘긴다.
fn git_common_dir(directory: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git").args(["-C", &directory.to_string_lossy(), "rev-parse", "--git-common-dir"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    let absolute = if Path::new(&text).is_absolute() { PathBuf::from(text) } else { directory.join(&text) };
    std::fs::canonicalize(absolute).ok()
}

/// 같은 폴더거나 같은 git common dir의 다른 worktree(격리 작업)면 참(원본 `sameRepository`).
fn same_repository(workspace: &Path, target: &Path) -> bool {
    let (Ok(workspace_real), Ok(target_real)) = (std::fs::canonicalize(workspace), std::fs::canonicalize(target)) else { return false };
    if workspace_real == target_real {
        return true;
    }
    match (git_common_dir(&workspace_real), git_common_dir(&target_real)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn worktree_selector_allowed(binding: &GjcSessionBinding, raw_target: &str) -> bool {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return false;
    }
    let resolved = if Path::new(trimmed).is_absolute() { PathBuf::from(trimmed) } else { binding.invocation_cwd.join(trimmed) };
    same_repository(&binding.worktree_root, &resolved)
}

/// 원본 `rejectUnboundGjcCommand`.
fn reject_unbound_gjc_command(words: &[String], options: &Options) -> Option<Check> {
    let binding = options.binding?;
    let allowed = bound_session_ids(binding);
    let mut session_selectors: Vec<String> = separate_flag_values(words, "--session-id").iter().map(|s| (*s).to_string()).collect();
    session_selectors.extend(inline_state_session_ids(words));
    if session_selectors.iter().any(|v| !allowed.contains(v.trim())) {
        return Some(deny(GJC_SESSION_BIND_REASON));
    }
    if separate_flag_values(words, "--worktree-root").iter().any(|v| !worktree_selector_allowed(binding, v)) {
        return Some(deny(GJC_WORKTREE_BIND_REASON));
    }
    None
}

/// 원본 `validateMatchedGjcCommand`.
fn validate_matched_gjc_command(words: &[String], options: &Options) -> Check {
    if let Some(git_write) = reject_git_host_access(words) {
        return git_write;
    }
    if words.first().map(String::as_str) != Some("gjc") {
        return allow();
    }
    match words.get(1).map(String::as_str) {
        Some("ralplan") => {
            if !words.iter().any(|w| w == "--write") {
                return deny("restricted role-agent bash only allows `gjc ralplan --write ...`");
            }
            reject_unbound_gjc_command(words, options).unwrap_or_else(allow)
        }
        Some("state") => {
            let classification = classify_state_action(words);
            let Some((action, _target)) = classification.parsed else {
                return deny(classification.reason.unwrap_or_else(|| "restricted role-agent bash only allows documented `gjc state` action shapes".into()));
            };
            if !ALLOWED_STATE_ACTIONS.contains(&action.as_str()) {
                return deny(format!("restricted role-agent bash does not allow `gjc state {action}`"));
            }
            reject_unbound_gjc_command(words, options).unwrap_or_else(allow)
        }
        _ => reject_unbound_gjc_command(words, options).unwrap_or_else(allow),
    }
}

/// 원본 `commandAllowedPrefixesReason`.
fn allowed_prefixes_reason(prefixes: &[String], profile: Option<Profile>) -> String {
    let list = prefixes.join(", ");
    if profile.is_some_and(Profile::is_read_only) {
        format!("read-only bash only allows commands starting with: {list}")
    } else {
        format!("restricted role-agent bash only allows commands starting with: {list}")
    }
}

// ─── 공개 게이트 ─────────────────────────────────────────────

/// 원본 `checkBashAllowedPrefixes`. `allowed_prefixes`는 정규화 전의 목록(빈·공백 항목은 안에서 걸러진다).
pub fn check_bash_allowed_prefixes(command: &str, allowed_prefixes: &[String], options: &Options) -> Check {
    let normalized = normalized_bash_prefixes(allowed_prefixes);
    if normalized.is_empty() {
        return allow();
    }
    let parsed = parse_shell_words(command.trim());
    if let Some(reason) = parsed.reason {
        return deny(reason);
    }
    if parsed.words.is_empty() {
        return deny("empty command is not allowed in restricted bash mode");
    }
    if !normalized.iter().any(|prefix| words_start_with(&parsed.words, &prefix_words(prefix))) {
        return deny(allowed_prefixes_reason(&normalized, options.profile));
    }
    if options.profile.is_some_and(Profile::is_read_only) {
        return validate_read_only_command(&parsed.words);
    }
    validate_matched_gjc_command(&parsed.words, options)
}

/// PATH에서 실행 파일을 찾는다(원본 `resolvedExternalCommand` = `Bun.which(command, {PATH})`).
fn resolved_external_command(command: &str) -> Option<String> {
    fn is_executable(p: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        p.is_file() && std::fs::metadata(p).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    if command.contains('/') {
        let p = Path::new(command);
        return is_executable(p).then(|| command.to_string());
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(command);
        if is_executable(&cand) {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// 원본 `shellQuote`: `'`는 `'"'"'`로 닫아 이어 붙인다.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// 원본 `disableGitExternalHelpers`: diff 계열 git 명령은 서브커맨드 직후에 `--no-ext-diff --no-textconv`를 끼운다.
fn disable_git_external_helpers(command_name: &str, argv: &[String]) -> Vec<String> {
    if command_name != "git" || !GIT_DIFF_FAMILY_SUBCOMMANDS.contains(&argv.get(1).map_or("", String::as_str)) {
        return argv.to_vec();
    }
    let mut next = argv.to_vec();
    next.splice(2..2, ["--no-ext-diff".to_string(), "--no-textconv".to_string()]);
    next
}

/// 원본 `normalizeWorkflowBashCommand`: 게이트를 통과한 명령을 `'푼 실행파일' '인자'…`로 다시 적는다.
/// 호출자는 셸 스냅샷·접두도 끈다(스냅샷 함수가 그 절대 경로 이름을 가질 수 있으므로).
pub fn normalize_workflow_bash_command(command: &str, allowed_prefixes: &[String], options: &Options) -> Option<String> {
    if options.profile.is_some_and(Profile::is_read_only) {
        return None;
    }
    let gate = check_bash_allowed_prefixes(command, allowed_prefixes, &Options { profile: Some(Profile::Workflow), binding: options.binding });
    if !gate.allowed {
        return None;
    }
    let parsed = parse_shell_words(command.trim());
    if parsed.reason.is_some() || parsed.words.is_empty() {
        return None;
    }
    let (head, rest) = parsed.words.split_first()?;
    let resolved_head = resolved_external_command(head)?;
    let argv: Vec<String> = std::iter::once(resolved_head).chain(rest.iter().cloned()).collect();
    Some(disable_git_external_helpers(head, &argv).iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "))
}

/// 원본 `normalizeReadOnlyBashCommand`.
pub fn normalize_read_only_bash_command(command: &str) -> Option<String> {
    let parsed = parse_shell_words(command.trim());
    if parsed.reason.is_some() || parsed.words.is_empty() {
        return None;
    }
    if !validate_read_only_command(&parsed.words).allowed {
        return None;
    }
    let (head, rest) = parsed.words.split_first()?;
    let resolved_head = resolved_external_command(head)?;
    Some(std::iter::once(resolved_head).chain(rest.iter().cloned()).map(|a| shell_quote(&a)).collect::<Vec<_>>().join(" "))
}

// ─── 자식 세션 제한 합치기(원본 `resolveChildBashRestriction`) ──

/// 합친 자식 bash 자세(원본 `{bashRestrictionProfile?, bashAllowedPrefixes?}`: 둘 다 없을 수 있다).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildBash {
    pub profile: Option<Profile>,
    pub prefixes: Option<Vec<String>>,
}

/// 원본 `resolveChildBashRestriction`: 제한 없는 부모는 자식 허용 목록을 그대로 둔다.
/// 제한된 부모는 자식 목록이 좁힐 수만 있다. 겹침이 없으면 read-only + `[";"]` 센티널이다.
pub fn resolve_child_bash_restriction(parent_profile: Option<Profile>, parent_prefixes: &[String], child_prefixes: &[String]) -> ChildBash {
    let parent = normalized_bash_prefixes(parent_prefixes);
    let child = normalized_bash_prefixes(child_prefixes);
    if parent_profile.is_none() && parent.is_empty() {
        return ChildBash { profile: None, prefixes: (!child.is_empty()).then_some(child) };
    }
    let prefixes: Option<Vec<String>> = if parent.is_empty() {
        (!child.is_empty()).then_some(child)
    } else if child.is_empty() {
        Some(parent)
    } else {
        let mut merged: Vec<String> = Vec::new();
        for p in &parent {
            for c in &child {
                if bash_prefix_covers(c, p) {
                    merged.push(p.clone());
                } else if bash_prefix_covers(p, c) {
                    merged.push(c.clone());
                }
            }
        }
        let unique = normalized_bash_prefixes(&merged);
        if unique.is_empty() {
            return ChildBash { profile: Some(Profile::ReadOnly), prefixes: Some(vec![CHILD_BASH_EMPTY_OVERLAP_PREFIX.to_string()]) };
        }
        Some(unique)
    };
    ChildBash { profile: parent_profile, prefixes }
}

/// 원본 `bashRestrictionBlocksEval`(tools/eval.ts): bash 허용 목록이 켜진 세션은 eval을 거절한다.
pub fn restriction_blocks_eval(profile: Option<Profile>, prefixes: &[String]) -> bool {
    profile.is_some_and(Profile::is_read_only) || prefixes.iter().any(|p| !p.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE_PREFIXES: &[&str] = &["gjc ralplan --write", "gjc state"];
    fn prefixes(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
    fn check(command: &str, list: &[&str]) -> Check {
        check_bash_allowed_prefixes(command, &prefixes(list), &Options::default())
    }
    fn check_ro(command: &str, list: &[&str]) -> Check {
        check_bash_allowed_prefixes(command, &prefixes(list), &Options { profile: Some(Profile::ReadOnly), binding: None })
    }
    fn denied_with(command: &str, list: &[&str], needle: &str) {
        let r = check(command, list);
        let reason = r.reason.clone().unwrap_or_default();
        assert!(!r.allowed, "{command}가 허용됐다");
        assert!(reason.contains(needle), "{command}: {reason}");
    }

    // ─── 원본 bash-allowed-prefixes.test.ts 이식 ─────────────

    #[test]
    fn state_argv_분류() {
        // 원본 "classifies known manifest flags with their declared arity": --args는 매니페스트 planned value 인자.
        let c = classify_state_argv(&["write", "--mode", "ralplan", "--args", "manifest-value", "--json"].map(String::from));
        assert!(c.unknown_flags.is_empty());
        let args = c.flags.iter().find(|f| f.name == "--args").unwrap();
        assert_eq!((args.arity, args.malformed), (Arity::Value, false));
        let json = c.flags.iter().find(|f| f.name == "--json").unwrap();
        assert_eq!((json.arity, json.malformed), (Arity::Boolean, false));
        // 원본 "classifies read migration by its runtime-effective action".
        let c = classify_state_argv(&["ralplan", "read", "--migrate", "--force"].map(String::from));
        assert_eq!((c.action.as_str(), c.effective_action.as_str()), ("read", "migrate"));
        assert_eq!(c.runtime_selector_candidates.iter().find_map(|s| s.value.clone()).as_deref(), Some("ralplan"));
    }

    #[test]
    fn state_게이트가_분류된_유효_동작과_맞는다() {
        // 원본 "keeps classifier-effective actions and restricted policy decisions conformant".
        for (command, allowed) in [
            ("gjc state read --mode ralplan --json", true),
            ("gjc state ralplan read --migrate --force --json", false),
            ("gjc state clear --mode ralplan --json", false),
        ] {
            assert_eq!(check(command, ROLE_PREFIXES).allowed, allowed, "{command}");
        }
    }

    #[test]
    fn git_diff가_저장소_밖을_쓰는_선택지를_막는다() {
        for command in ["git diff --output=/tmp/pwn", "git diff --no-index a b"] {
            denied_with(command, &["git diff"], "git --output or --no-index");
        }
        assert!(check("git diff --stat", &["git diff"]).allowed);
    }

    #[test]
    fn ralplan_형태() {
        assert!(check("gjc ralplan --write --stage architect --stage_n 1 --artifact 'Architect verdict'", ROLE_PREFIXES).allowed);
        assert!(check("gjc ralplan --write --stage critic --stage_n 1 --artifact-env GJC_RALPLAN_ARTIFACT --json", ROLE_PREFIXES).allowed);
        denied_with("gjc ralplan --consensus 'task'", ROLE_PREFIXES, "gjc ralplan --write");
    }

    #[test]
    fn state_정본_대상_허용() {
        for command in [
            "gjc state ralplan write --input '{\"current_phase\":\"handoff\"}' --json",
            "gjc state deep-interview",
            "gjc state read --mode ralplan --json",
            "gjc state ultragoal write --input '{\"current_phase\":\"handoff\"}' --json",
            "gjc state autoresearch contract",
        ] {
            assert_eq!(check(command, ROLE_PREFIXES), allow(), "{command}");
        }
    }

    #[test]
    fn state_알_수_없는_대상_거절() {
        for command in ["gjc state", "gjc state unknown write --json", "gjc state write --mode unknown --input '{}'"] {
            denied_with(command, ROLE_PREFIXES, "canonical workflow skill");
        }
        denied_with("gjc state write --mode=ralplan --input '{}'", ROLE_PREFIXES, "documented `gjc state` action shapes");
        denied_with("gjc state ralplan clear --json", ROLE_PREFIXES, "gjc state clear");
        denied_with("gjc state ralplan handoff --to team --json", ROLE_PREFIXES, "gjc state handoff");
        denied_with("gjc state ralplan read --migrate --force --json", ROLE_PREFIXES, "gjc state migrate");
        denied_with("gjc state ralplan nope --json", ROLE_PREFIXES, "documented `gjc state` action shapes");
    }

    #[test]
    fn 빈_인용_선택자_뒤의_파괴_동작() {
        for command in [
            "gjc state --thread-id \"\" handoff ralplan --to team --session-id SESSION --json",
            "gjc state --thread-id '' clear ralplan --session-id SESSION --json",
        ] {
            assert!(!check(command, ROLE_PREFIXES).allowed, "{command}");
        }
        for action in ["clear", "handoff"] {
            for selector in ["--thread-id", "--turn-id", "--session-id"] {
                for empty in ["\"\"", "''"] {
                    let suffix = if action == "handoff" { "--to team" } else { "--json" };
                    let command = format!("gjc state {selector} {empty} {action} ralplan {suffix}");
                    assert!(!check(&command, ROLE_PREFIXES).allowed, "{command}");
                }
            }
        }
    }

    #[test]
    fn state_선택자_충돌과_반복() {
        for (command, needle) in [
            ("gjc state ralplan write --mode team --input '{}'", "conflicting"),
            ("gjc state write --mode ralplan --mode team --input '{}'", "conflicting"),
            ("gjc state write team --mode ralplan --input '{}'", "disagree"),
            ("gjc state write --mode ralplan --input '{\"mode\":\"team\"}'", "disagree"),
        ] {
            denied_with(command, ROLE_PREFIXES, needle);
        }
        for command in [
            "gjc state write --mode \"\" --mode ralplan --input '{\"current_phase\":\"handoff\"}' --json",
            "gjc state write --input '{}' --input '{\"mode\":\"ralplan\",\"current_phase\":\"handoff\"}' --json",
            "gjc state write --mode '' --mode ralplan --input '{}'",
            "gjc state write --mode ralplan --mode ralplan --input '{}'",
            "gjc state write --mode ralplan --input '{}' --input '{}'",
            "gjc state write --mode ralplan --input \"\" --input '{}'",
            "gjc state write --mode ralplan --input '' --input '{}'",
        ] {
            denied_with(command, ROLE_PREFIXES, "repeated");
        }
        // 동의하는 선택자는 허용한다.
        assert_eq!(check("gjc state ralplan write --input '{\"mode\":\"ralplan\",\"current_phase\":\"handoff\"}' --json", ROLE_PREFIXES), allow());
    }

    #[test]
    fn state_플래그_형태() {
        for command in ["gjc state ralplan read --unknown", "gjc state ralplan write --mode", "gjc state ralplan write --input"] {
            denied_with(command, ROLE_PREFIXES, "documented `gjc state` action shapes");
        }
        denied_with("gjc state write --mode ralplan --input @payload.json", ROLE_PREFIXES, "file-backed");
    }

    #[test]
    fn 셸_확장과_결합() {
        denied_with("gjc state ralplan $ACTION --json", ROLE_PREFIXES, "shell expansion character");
        denied_with("gjc state \"${X:-handoff}\" --mode ralplan --to team", ROLE_PREFIXES, "shell expansion character");
        denied_with("gjc state ralplan\\ clear --json", ROLE_PREFIXES, "backslash escapes");
        denied_with("gjc ralplan --write --stage critic --artifact ok; rm -rf .gjc", ROLE_PREFIXES, "shell control operator");
        let r = check("git status && git log", ROLE_PREFIXES);
        assert!(!r.allowed);
        let reason = r.reason.unwrap();
        assert!(reason.contains("shell control operator '&'") && reason.contains("one simple command per bash call") && reason.contains("pass the directory as `cwd`"), "{reason}");
        denied_with("echo verdict", ROLE_PREFIXES, "restricted role-agent bash only allows commands starting with");
    }

    #[test]
    fn 단어_중간_물결은_허용_시작_물결은_거절() {
        let git = &["gjc ralplan --write", "gjc state", "git diff", "git show", "git log", "git rev-parse"];
        for command in ["git diff HEAD~1", "git show HEAD~2", "git diff HEAD~1..HEAD", "git log HEAD~5", "git rev-parse HEAD~3", "git diff HEAD~1 -- src/a.ts"] {
            assert!(check(command, git).allowed, "{command}");
        }
        for command in ["git diff ~/secrets", "git show ~", "git log ~root", "git diff -- ~/x"] {
            denied_with(command, git, "shell expansion character");
        }
    }

    #[test]
    fn 대입어_물결() {
        let git = &["git diff"];
        for command in [
            "git diff A=~",
            "git diff A=~/p",
            "git diff A=~user",
            "git diff foo=~root/bar",
            "git diff A=x:~",
            "git diff b=pre:~",
            "git diff a=x:~:y:~",
            "git diff a=:~",
            "git diff a=~~",
            "git diff A+=~",
            "git diff A+=~/p",
            "git diff A+=~user",
            "git diff A+=x:~",
            "git diff A+=x:~:y:~",
        ] {
            denied_with(command, git, "shell expansion character '~'");
        }
        for command in [
            "git diff a+=x~y",
            "git diff a+=b=~",
            "git diff a++=~",
            "git diff +=~",
            "git diff a+b=~",
            "git diff --opt=~",
            "git diff a-b=~",
            "git diff 1abc=~",
            "git diff =~",
            "git diff a~b=c:~",
            "git diff a=x~y",
            "git diff a=x:y~z",
            "git diff a=b=~",
            "git diff a='~'",
            "git diff a=\"~\"",
            "git diff a=b HEAD~1",
            "git diff HEAD~1 a=b",
        ] {
            assert!(check(command, git).allowed, "{command}");
        }
        // 공백 뒤 새 토큰은 대입 추적을 다시 시작한다.
        denied_with("git diff HEAD~1 A=~", git, "shell expansion character '~'");
    }

    #[test]
    fn read_only_프로필() {
        // 접두가 비어 있어도 프로필만으로 검사한다(원본: check는 빈 접두면 통과 — read-only 게이트는 접두가 있을 때만 호출된다는 점에 유의).
        for command in ["file -m --compile sample.txt", "file --magic-file=--compile sample.txt", "file -e --comp sample.txt", "file -f --compile", "file -P --compile sample.txt", "file -- --compile"] {
            assert_eq!(check_ro(command, &["file"]), allow(), "{command}");
        }
        for command in ["file -C -m magic", "file -bC -m magic", "file --compile -m magic", "file --comp -m magic", "file -m -- --compile", "file --magic-file -- --comp", "file -FC -C -m magic"] {
            denied_with_ro(command, "read-only bash does not allow file magic compilation");
        }
        denied_with_ro("rg --pre cat -e x", "read-only bash does not allow ripgrep preprocessors");
        denied_with_ro("rg -z -e x", "read-only bash does not allow ripgrep compressed-file subprocesses");
        denied_with_ro("tree -o out.txt", "read-only bash does not allow tree output-file writes");
        // 접두가 먼저 걸러진 뒤 검사 명령인지 본다(접두 불일치는 접두 문구로 거절).
        {
            let r = check_ro("echo hi", &["file", "rg", "tree", "ls"]);
            let reason = r.reason.clone().unwrap_or_default();
            assert!(!r.allowed && reason.contains("read-only bash only allows commands starting with"), "{reason}");
        }
        {
            let r = check_ro("echo hi", &["echo"]);
            let reason = r.reason.clone().unwrap_or_default();
            assert!(!r.allowed && reason.contains("read-only bash only allows approved inspection commands"), "{reason}");
        }
    }

    fn denied_with_ro(command: &str, needle: &str) {
        let r = check_ro(command, &["file", "rg", "tree", "ls"]);
        let reason = r.reason.clone().unwrap_or_default();
        assert!(!r.allowed, "{command}가 허용됐다");
        assert!(reason.contains(needle), "{command}: {reason}");
    }

    // ─── 원본 bash-workflow-command-binding.test.ts 이식 ─────

    #[test]
    fn workflow_git_검사_허용() {
        for command in [
            "git status",
            "git diff",
            "git diff --stat",
            "git diff --text",
            "git diff --no-ext-diff",
            "git diff --no-textconv",
            "git diff -- f",
            "git diff -- --ext-diff",
            "git log --oneline -20",
            "git show HEAD",
            "git blame -- src/a.ts",
            "git rev-parse HEAD",
            "git ls-files",
            "git diff HEAD~1",
        ] {
            let git_prefixes = &[
                "gjc ralplan --write",
                "gjc state",
                "git status",
                "git diff",
                "git log",
                "git show",
                "git blame",
                "git rev-parse",
                "git ls-files",
            ];
            assert!(check(command, git_prefixes).allowed, "{command}");
        }
    }

    #[test]
    fn workflow_git_외부_도우미_거절() {
        let git_prefixes = &["git diff", "git log", "git show", "git blame"];
        for command in ["git diff --ext-diff", "git diff --textconv", "git diff --ext-diff=driver", "git log -p --textconv", "git show --ext-diff -- f", "git blame --textconv -- f"] {
            denied_with(command, git_prefixes, "external diff or textconv");
        }
    }

    #[test]
    fn workflow_정규화() {
        let Some(git) = resolved_external_command("git") else { return };
        let opts = Options { profile: Some(Profile::Workflow), binding: None };
        // diff 계열은 서브커맨드 직후에 --no-ext-diff --no-textconv를 끼운다.
        let n = normalize_workflow_bash_command("git diff --stat", &prefixes(&["git diff"]), &opts).unwrap();
        assert_eq!(n, format!("'{git}' 'diff' '--no-ext-diff' '--no-textconv' '--stat'"));
        // diff 계열이 아니면 넣지 않는다.
        let n = normalize_workflow_bash_command("git status", &prefixes(&["git status"]), &opts).unwrap();
        assert_eq!(n, format!("'{git}' 'status'"));
        // 허용 접두가 아니거나 프로필이 read-only면 None.
        assert!(normalize_workflow_bash_command("echo x", &prefixes(&["git status"]), &opts).is_none());
        assert!(normalize_workflow_bash_command("git status", &prefixes(&["git status"]), &Options { profile: Some(Profile::ReadOnly), binding: None }).is_none());
        // PATH에 없는 명령도 None.
        assert!(normalize_workflow_bash_command("git status", &prefixes(&["git status"]), &opts).is_some());
        assert!(normalize_read_only_bash_command("git status").is_none(), "git은 read-only 명령이 아니다");
        assert_eq!(normalize_read_only_bash_command("pwd").map(|s| s.contains("pwd")), Some(true));
    }

    // ─── 원본 bash-restriction-inherit.test.ts 이식 ────────────

    #[test]
    fn 자식_제한_합치기() {
        // 제한 없는 부모는 자식 목록을 그대로 둔다.
        let r = resolve_child_bash_restriction(None, &[], &prefixes(&["pwd"]));
        assert_eq!(r, ChildBash { profile: None, prefixes: Some(prefixes(&["pwd"])) });
        // 부모 목록은 자식이 없으면 그대로 이어진다.
        let r = resolve_child_bash_restriction(Some(Profile::ReadOnly), &prefixes(&["pwd", "ls"]), &[]);
        assert_eq!(r, ChildBash { profile: Some(Profile::ReadOnly), prefixes: Some(prefixes(&["pwd", "ls"])) });
        // 자식이 좁히면 좁은 쪽이 이긴다.
        let r = resolve_child_bash_restriction(None, &prefixes(&["git"]), &prefixes(&["git status"]));
        assert_eq!(r.prefixes, Some(prefixes(&["git status"])));
        let r = resolve_child_bash_restriction(None, &prefixes(&["git status"]), &prefixes(&["git"]));
        assert_eq!(r.prefixes, Some(prefixes(&["git status"])));
        // 겹침이 없으면 read-only + [";"]다.
        let r = resolve_child_bash_restriction(None, &prefixes(&["git status"]), &prefixes(&["pwd"]));
        assert_eq!(r, ChildBash { profile: Some(Profile::ReadOnly), prefixes: Some(prefixes(&[";"])) });
        // 겹침 없는 자식(read-only + [";"])은 무엇도 허용되지 않는다(인용 형태도).
        let opts = Options { profile: r.profile, binding: None };
        for command in ["id", "pwd", "cat secret.txt", "git status", "gjc __no_inherited_bash_overlap__", "gjc __no_inherited_bash_overlap__ --write", "gjc __no_inherited_bash_overlap__ extra", ";", "';'"] {
            assert!(!check_bash_allowed_prefixes(command, &r.prefixes.clone().unwrap(), &opts).allowed, "{command}");
        }
        // 공백 접두는 제한이 아니다.
        assert!(!restriction_blocks_eval(None, &prefixes(&["  ", "\t"])));
        assert!(restriction_blocks_eval(Some(Profile::ReadOnly), &[]));
        assert!(restriction_blocks_eval(None, &prefixes(&["git status"])));
    }

    #[test]
    fn 세션_바인딩() {
        let root = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("gjc-bind-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let binding = GjcSessionBinding { session_id: Some("current-session".into()), credential_session_id: Some("owner-session".into()), worktree_root: root.clone(), invocation_cwd: root.clone() };
        let opts = Options { profile: None, binding: Some(&binding) };
        let gate = |c: &str| check_bash_allowed_prefixes(c, &prefixes(ROLE_PREFIXES), &opts);
        for command in [
            "gjc state ralplan write --session-id victim-session --input '{\"current_phase\":\"handoff\"}' --json",
            "gjc state ralplan write --input '{\"session_id\":\"victim-session\",\"current_phase\":\"handoff\"}' --json",
            "gjc ralplan --write --session-id victim-session --stage critic --stage_n 1 --artifact x",
        ] {
            let r = gate(command);
            assert!(!r.allowed && r.reason.as_deref().unwrap_or_default().contains("current session"), "{command}: {:?}", r.reason);
        }
        for command in [
            "gjc state ralplan read --json",
            "gjc state ralplan write --session-id current-session --input '{\"current_phase\":\"handoff\"}' --json",
            "gjc state ralplan write --input '{\"session_id\":\"owner-session\",\"current_phase\":\"handoff\"}' --json",
            "gjc ralplan --write --session-id owner-session --stage critic --stage_n 1 --artifact x",
        ] {
            assert!(gate(command).allowed, "{command}: {:?}", gate(command).reason);
        }
        // 다른 worktree는 거절, 자기 폴더로의 심볼릭 링크는 허용.
        let other = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("gjc-bind-other-{}", std::process::id()));
        std::fs::create_dir_all(&other).unwrap();
        let link = root.join("self-link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let r = gate(&format!("gjc ralplan --write --worktree-root '{}' --stage critic --stage_n 1 --artifact x", other.display()));
        assert!(!r.allowed && r.reason.as_deref().unwrap_or_default().contains("current repository"), "{:?}", r.reason);
        assert!(gate(&format!("gjc ralplan --write --worktree-root '{}' --stage critic --stage_n 1 --artifact x", link.display())).allowed);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }
}

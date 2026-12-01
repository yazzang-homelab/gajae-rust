//! `/contribute-pr`(별칭 `/contribution-prep`)의 산출물 만들기(원본 `session/contribution-prep.ts`의 `prepareContributionPrep`).
//!
//! `<cwd>/.gjc/contribution-prep/<ISO 시각>/`에 transcript.md·summary.md·changed-files.txt·git-diff.patch·environment.md·
//! worker-prompt.md·manifest.json을 쓰고, 모든 글은 원본 `redactContributionPrepText`와 같은 규칙으로 비밀을 가린다.
//! 원본과 다른 점: environment.md의 `bun: <판>` 줄은 Bun 런타임이 없으므로 `gjcn: <판>`으로 쓴다.
//! TUI 경로는 워커를 띄우지 않으므로(`spawnWorker: false`) 워커 실행 부분은 옮기지 않았다.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use gjc_core::message::{AssistantContent, Message, UserContent, UserContentBlock};

const MAX_TRANSCRIPT_MESSAGES: usize = 20;
const MAX_GIT_OUTPUT_CHARS: usize = 60000;
const MAX_REDACTION_INPUT_CHARS: usize = 1_000_000;
const MAX_GIT_RAW_OUTPUT_BYTES: usize = MAX_REDACTION_INPUT_CHARS;
const MAX_JSON_TOKENS: usize = 20_000;
const MAX_JSON_REPLACEMENTS: usize = 10_000;

/// 가린 종류 이름(원본 `RedactionState.labels`).
#[derive(Default)]
pub struct Redactions {
    labels: BTreeSet<&'static str>,
}

/// 원본 `ContributionPrepResult`(쓰는 칸만).
pub struct Prepared {
    pub manifest_path: PathBuf,
    pub worker_prompt_path: PathBuf,
}

pub struct Context<'a> {
    pub session_id: &'a str,
    pub cwd: &'a Path,
    pub session_file: Option<&'a Path>,
    pub messages: &'a [Message],
    pub custom_instructions: Option<&'a str>,
    /// 원본 `options.artifactRoot`(없으면 `<cwd>/.gjc/contribution-prep`).
    pub artifact_root: Option<&'a str>,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `text.slice(0, n)`(UTF-16 단위). 대리쌍 가운데서 끊기면 그 글자는 뺀다.
fn utf16_head(s: &str, units: usize) -> &str {
    let mut used = 0;
    for (i, ch) in s.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return &s[..i];
        }
    }
    s
}

/// 원본 `limitText`.
fn limit_text(text: String, max_chars: usize) -> String {
    let len = utf16_len(&text);
    if len <= max_chars {
        return text;
    }
    format!("{}\n\n[truncated {} chars]", utf16_head(&text, max_chars), len - max_chars)
}

/// 원본 `replaceRegex`(regex 크레이트판).
fn replace_re(text: String, re: &regex::Regex, rep: &str, state: &mut Redactions, label: &'static str) -> String {
    if !re.is_match(&text) {
        return text;
    }
    state.labels.insert(label);
    re.replace_all(&text, rep).into_owned()
}

/// 원본 `replaceRegex`(되돌아보기·역참조가 필요한 식, fancy-regex판).
fn replace_fancy(text: String, re: &fancy_regex::Regex, rep: &str, state: &mut Redactions, label: &'static str) -> String {
    if !re.is_match(&text).unwrap_or(false) {
        return text;
    }
    state.labels.insert(label);
    re.replace_all(&text, rep).into_owned()
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new($pat).expect("정규식"));
    };
}
macro_rules! fre {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<fancy_regex::Regex> = LazyLock::new(|| fancy_regex::Regex::new($pat).expect("정규식"));
    };
}

fre!(AWS_KEY_ID, r"(^|[^0-9A-Za-z])(?:AKIA|ASIA)[0-9A-Z]{16}(?![0-9A-Za-z])");
// 원본 상한 {8,1000000}은 입력이 100만 자로 묶여 있어 {8,}과 같다.
fre!(AWS_XML, r"(?i)(<((?:[A-Za-z_][A-Za-z0-9_.-]*:)?(?:SecretAccessKey|SessionToken))>)[^<]{8,}(</\2>)");
fre!(
    AWS_QUOTED,
    r#"(?i)(^|[^A-Za-z0-9_-])(["']?(?:(?:aws[_-]?)?secret[_-]?access[_-]?key|(?:aws[_-]?)?session[_-]?token|x[_-]?amz[_-]?security[_-]?token)["']?\s*[=:]\s*)(\$?)(["'`])([^"'`\r\n]{8,})\4"#
);
re!(
    AWS_BARE,
    r#"(?i)(^|[^A-Za-z0-9_-])(["']?(?:(?:aws[_-]?)?secret[_-]?access[_-]?key|(?:aws[_-]?)?session[_-]?token|x[_-]?amz[_-]?security[_-]?token)["']?\s*[=:]\s*)[^\s"'`,;{}\[\]()&<>#]{8,}"#
);
re!(JSON_STRING, r#""(?:\\(?:["\\/bfnrt]|u[0-9A-Fa-f]{4})|[^"\\\r\n])*""#);
re!(JSON_SEPARATOR, r"^\s*:\s*");
re!(TOKENS_A, r"(?-u:\b)(?:sk|pk|rk|xox[baprs])-[-_A-Za-z0-9]{12,}(?-u:\b)");
re!(TOKENS_B, r"(?-u:\b)(?:gh[opsur]_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,})(?-u:\b)");
re!(
    PROVIDER_KEYS,
    r"(?i)(?-u:\b)((?:ANTHROPIC|OPENAI|GITHUB|GOOGLE|GEMINI|KAGI|TAVILY|EXA|PERPLEXITY|ZAI|KIMI|BRAVE|SEARXNG|AWS)_[A-Z0-9_]*(?:KEY|TOKEN|SECRET|COOKIE|PASSWORD))\s*=\s*[^\s\n]+"
);
re!(AUTH_HEADERS, r"(?i)(?-u:\b)(Authorization|Proxy-Authorization)\s*:\s*(?:Bearer|Basic|Token)\s+[^\s\n]+");
re!(COOKIES, r"(?i)(?-u:\b)(Cookie|Set-Cookie)\s*:\s*[^\n]+");
re!(
    PRIVATE_ENDPOINTS,
    r#"(?i)https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0|10\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}|172\.(?:1[6-9]|2[0-9]|3[0-1])\.[0-9]{1,3}\.[0-9]{1,3}|192\.168\.[0-9]{1,3}\.[0-9]{1,3})[^\s)>'"]*"#
);

fn redact_aws_access_key_ids(text: String, state: &mut Redactions) -> String {
    replace_fancy(text, &AWS_KEY_ID, "${1}[REDACTED_AWS_KEY_ID]", state, "aws_keys")
}

/// 원본 `isAwsSecretField`.
fn is_aws_secret_field(value: &str) -> bool {
    let normalized: String = value.to_lowercase().chars().filter(|c| *c != '_' && *c != '-').collect();
    matches!(normalized.as_str(), "secretaccesskey" | "sessiontoken" | "awssecretaccesskey" | "awssessiontoken" | "xamzsecuritytoken")
}

/// 원본 `redactAwsLabeledValues`.
fn redact_aws_labeled_values(text: String, state: &mut Redactions) -> String {
    let redacted = redact_aws_access_key_ids(text, state);
    let redacted = replace_fancy(redacted, &AWS_XML, "${1}[REDACTED_SECRET]${3}", state, "aws_keys");
    let redacted = replace_fancy(redacted, &AWS_QUOTED, "${1}${2}${3}${4}[REDACTED_SECRET]${4}", state, "aws_keys");
    replace_re(redacted, &AWS_BARE, "${1}${2}[REDACTED_SECRET]", state, "aws_keys")
}

/// 원본 `redactAwsJsonStrings`: JSON 문자열 안(중첩 3단까지)의 AWS 비밀을 가린다.
fn redact_aws_json_strings(text: &str, state: &mut Redactions, depth: usize) -> String {
    let tokens: Vec<(usize, usize)> = JSON_STRING.find_iter(text).map(|m| (m.start(), m.end())).collect();
    if tokens.len() > MAX_JSON_TOKENS {
        state.labels.insert("oversized_content");
        return "[REDACTED_OVERSIZED_CONTENT]".into();
    }
    let mut replacements: BTreeMap<usize, (usize, String)> = BTreeMap::new();
    for (index, &(start, end)) in tokens.iter().enumerate() {
        let Ok(decoded) = serde_json::from_str::<String>(&text[start..end]) else { continue };
        if is_aws_secret_field(&decoded)
            && let Some(sep) = JSON_SEPARATOR.find(&text[end..])
            && let Some(&(vstart, vend)) = tokens.get(index + 1)
            && vstart == end + sep.end()
        {
            let value = serde_json::from_str::<String>(&text[vstart..vend]).unwrap_or_default();
            if utf16_len(&value) >= 8 {
                replacements.insert(vstart, (vend, "\"[REDACTED_SECRET]\"".into()));
            }
        }
        let nested = if depth >= 3 { "[REDACTED_NESTED_CONTENT]".to_string() } else { redact_aws_json_strings(&decoded, state, depth + 1) };
        let redacted = redact_aws_labeled_values(nested, state);
        if redacted != decoded && !replacements.contains_key(&start) {
            replacements.insert(start, (end, serde_json::to_string(&redacted).unwrap_or_default()));
        }
    }
    if replacements.is_empty() {
        return text.to_string();
    }
    if replacements.len() > MAX_JSON_REPLACEMENTS {
        state.labels.insert("oversized_content");
        return "[REDACTED_OVERSIZED_CONTENT]".into();
    }
    state.labels.insert("aws_keys");
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, (end, value)) in replacements {
        // 원본도 겹치는 교체를 따로 막지 않는다(값 토큰은 키 토큰 뒤라 겹치지 않는다).
        if start < cursor {
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(&value);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|h| !h.is_empty())
}

fn shorten(path: &str) -> String {
    gjc_ui::tool_render::render_utils::shorten_path(path, home_dir().as_deref())
}

/// 원본 `redactContributionPrepText`.
pub fn redact_text(text: &str, cwd: &Path, state: &mut Redactions) -> String {
    if utf16_len(text) > MAX_REDACTION_INPUT_CHARS {
        state.labels.insert("oversized_content");
        return "[REDACTED_OVERSIZED_CONTENT]".into();
    }
    let mut redacted = redact_aws_json_strings(text, state, 0);
    redacted = redact_aws_labeled_values(redacted, state);
    redacted = replace_re(redacted, &TOKENS_A, "[REDACTED_TOKEN]", state, "tokens");
    redacted = replace_re(redacted, &TOKENS_B, "[REDACTED_TOKEN]", state, "tokens");
    redacted = replace_re(redacted, &PROVIDER_KEYS, "${1}=[REDACTED_SECRET]", state, "provider_keys");
    redacted = replace_re(redacted, &AUTH_HEADERS, "${1}: [REDACTED_AUTH_HEADER]", state, "auth_headers");
    redacted = replace_re(redacted, &COOKIES, "${1}: [REDACTED_COOKIE]", state, "cookies");
    redacted = replace_re(redacted, &PRIVATE_ENDPOINTS, "[REDACTED_PRIVATE_ENDPOINT]", state, "private_endpoints");
    if let Some(home) = home_dir()
        && redacted.contains(&home)
    {
        state.labels.insert("home_paths");
        redacted = redacted.replace(&home, "~");
    }
    let normalized = cwd.to_string_lossy().to_string();
    if !normalized.is_empty() && redacted.contains(&normalized) {
        state.labels.insert("cwd_paths");
        redacted = redacted.replace(&normalized, &shorten(&normalized));
    }
    redacted
}

/// 원본 `contentText`의 도구 호출 줄.
fn assistant_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .map(|part| match part {
            AssistantContent::Text(t) => t.text.clone(),
            AssistantContent::ToolCall(c) => format!("[tool call: {}] {}", c.name, serde_json::to_string(&c.arguments).unwrap_or_default()),
            AssistantContent::Thinking(_) => "[thinking]".into(),
            AssistantContent::RedactedThinking { .. } => "[redactedThinking]".into(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn user_text(content: &UserContent) -> String {
    match content {
        UserContent::Text(s) => s.clone(),
        UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|b| match b {
                UserContentBlock::Text(t) => t.text.clone(),
                UserContentBlock::Image(_) => "[image]".into(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// 원본 `formatMessage`. 사용자 메시지로 실린 custom 메시지는 원본의 `role: "custom"` 모양 JSON으로 적는다.
fn format_message(message: &Message) -> String {
    match message {
        Message::User(u) => match &u.custom {
            Some(meta) => {
                let mut obj = serde_json::Map::new();
                obj.insert("role".into(), "custom".into());
                obj.insert("customType".into(), meta.custom_type.clone().into());
                obj.insert("content".into(), serde_json::to_value(&u.content).unwrap_or_default());
                obj.insert("display".into(), meta.display.into());
                if let Some(details) = &meta.details {
                    obj.insert("details".into(), details.clone());
                }
                obj.insert("timestamp".into(), u.timestamp.into());
                format!("## custom\n\n{}\n", serde_json::Value::Object(obj))
            }
            None => format!("## user\n\n{}\n", user_text(&u.content)),
        },
        Message::Assistant(a) => format!("## assistant\n\n{}\n", assistant_text(&a.content)),
        Message::ToolResult(t) => format!("## toolResult: {}\n\n{}\n", t.tool_name, serde_json::to_string(&t.content).unwrap_or_default()),
        Message::Developer(d) => format!("## developer\n\n{}\n", serde_json::to_string(d).unwrap_or_default()),
    }
}

/// 원본 `gitOutput`: 실패·비정상 종료는 빈 글, 너무 크면 가림 표지.
fn git_output(cwd: &Path, args: &[&str], state: &mut Redactions, max_chars: usize) -> String {
    let Ok(out) = Command::new("git").args(args).current_dir(cwd).stdin(Stdio::null()).stderr(Stdio::null()).output() else {
        return String::new();
    };
    if out.stdout.len() > MAX_GIT_RAW_OUTPUT_BYTES {
        state.labels.insert("oversized_content");
        return "[REDACTED_OVERSIZED_CONTENT]".into();
    }
    if !out.status.success() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    limit_text(redact_text(text.trim(), cwd, state), max_chars)
}

/// 원본 `changedFiles`: `^..\s+`로 상태 칸을 떼는데, 앞 공백을 먼저 잘라 ` M x`는 `M x`로 남는다(원본 그대로).
fn changed_files(cwd: &Path, state: &mut Redactions) -> Vec<String> {
    static STATUS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^..\s+").expect("정규식"));
    git_output(cwd, &["status", "--short"], state, MAX_GIT_OUTPUT_CHARS)
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| STATUS.replace(l, "").into_owned())
        .collect()
}

/// 원본 `buildContributionPrepWorkerPrompt`.
pub fn worker_prompt(manifest_name: &str) -> String {
    [
        "Prepare a maintainer-friendly contribution draft from the redacted context dump.",
        "Read the manifest beside this worker prompt and its relative artifact file pointers. Do not assume transcript context was inlined here.",
        &format!("Manifest: {manifest_name}"),
        "Produce structured markdown with: title, problem summary, reproduction/context, proposed fix or implementation plan, affected files, tests to run, and uncertainty/remaining risks.",
        "Do not create GitHub issues, open PRs, push branches, or perform remote writes unless the user explicitly confirms that action in this fresh session.",
    ]
    .join("\n")
}

/// 원본 `safeWorkspaceLabel`: 홈 아래면 `~` 줄임, 아니면 마지막 이름.
fn workspace_label(cwd: &Path) -> String {
    let resolved = cwd.to_string_lossy().to_string();
    if let Some(home) = home_dir()
        && (resolved == home || resolved.starts_with(&format!("{home}/")))
    {
        return shorten(&resolved);
    }
    cwd.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| ".".into())
}

/// 원본 `assertSafeArtifactPath`.
fn assert_safe_artifact_path(dir: &Path) -> Result<(), String> {
    let mut state = Redactions::default();
    redact_text(&dir.to_string_lossy(), &dir.join("__gjc_path_probe__"), &mut state);
    if ["tokens", "aws_keys", "provider_keys", "auth_headers", "cookies"].iter().any(|l| state.labels.contains(l)) {
        return Err("Contribution prep artifact path contains credential-like material.".into());
    }
    Ok(())
}

fn write_artifact(dir: &Path, name: &'static str, description: &'static str, text: &str, list: &mut Vec<(&'static str, &'static str)>) -> Result<(), String> {
    std::fs::write(dir.join(name), format!("{}\n", text.trim_end())).map_err(|e| e.to_string())?;
    list.push((name, description));
    Ok(())
}

fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

/// 원본 `path.join(root, leaf)`: 글자 그대로 잇고 `.`·`..`·겹친 `/`를 접는다(상대 경로는 상대로 남는다).
fn normalize_join(root: &str, leaf: &str) -> PathBuf {
    let joined = format!("{root}/{leaf}");
    let absolute = joined.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let body = parts.join("/");
    PathBuf::from(if absolute { format!("/{body}") } else if body.is_empty() { ".".into() } else { body })
}

/// 원본 `prepareContributionPrep`(워커 실행 없이).
pub fn prepare(ctx: &Context<'_>) -> Result<Prepared, String> {
    let created_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let safe_timestamp = created_at.replace([':', '.'], "-");
    let dir = match ctx.artifact_root {
        Some(root) => normalize_join(root, &safe_timestamp),
        None => ctx.cwd.join(".gjc").join("contribution-prep").join(&safe_timestamp),
    };
    assert_safe_artifact_path(&dir)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let mut state = Redactions::default();
    let recent = &ctx.messages[ctx.messages.len().saturating_sub(MAX_TRANSCRIPT_MESSAGES)..];
    let mut artifacts = Vec::new();
    let label = workspace_label(ctx.cwd);
    let transcript = recent.iter().map(format_message).collect::<Vec<_>>().join("\n---\n");
    let text = redact_text(&transcript, ctx.cwd, &mut state);
    write_artifact(&dir, "transcript.md", "Redacted recent transcript window", &text, &mut artifacts)?;
    let summary = [
        "# Contribution prep context".to_string(),
        format!("Source session: {}", ctx.session_id),
        format!("Session file: {}", ctx.session_file.and_then(|f| f.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "(none)".into())),
        format!("Working directory: {label}"),
        match ctx.custom_instructions {
            Some(c) if !c.is_empty() => format!("Custom instructions: {c}"),
            _ => "Custom instructions: (none)".into(),
        },
    ]
    .join("\n");
    let text = redact_text(&summary, ctx.cwd, &mut state);
    write_artifact(&dir, "summary.md", "Current session summary and operator instructions", &text, &mut artifacts)?;

    let head = git_output(ctx.cwd, &["rev-parse", "HEAD"], &mut state, MAX_GIT_OUTPUT_CHARS);
    let git_head = (!head.is_empty()).then_some(head);
    let files = changed_files(ctx.cwd, &mut state);
    let text = redact_text(&files.join("\n"), ctx.cwd, &mut state);
    write_artifact(&dir, "changed-files.txt", "Changed files from git status", &text, &mut artifacts)?;
    let diff = git_output(ctx.cwd, &["diff", "--no-ext-diff"], &mut state, MAX_GIT_OUTPUT_CHARS);
    write_artifact(&dir, "git-diff.patch", "Bounded redacted git diff", &diff, &mut artifacts)?;
    let env = [
        format!("cwd: {label}"),
        format!("git_head: {}", git_head.as_deref().unwrap_or("unknown")),
        format!("platform: {}", std::env::consts::OS),
        format!("arch: {}", node_arch()),
        format!("gjcn: {}", env!("CARGO_PKG_VERSION")),
    ]
    .join("\n");
    let text = redact_text(&env, ctx.cwd, &mut state);
    write_artifact(&dir, "environment.md", "Redacted environment and reproduction metadata", &text, &mut artifacts)?;

    let manifest_path = dir.join("manifest.json");
    let worker_prompt_path = dir.join("worker-prompt.md");
    std::fs::write(&worker_prompt_path, format!("{}\n", worker_prompt("manifest.json"))).map_err(|e| e.to_string())?;
    let source_session_id = redact_text(ctx.session_id, ctx.cwd, &mut state);
    let cwd_label = redact_text(&label, ctx.cwd, &mut state);
    let changed: Vec<String> = files.iter().map(|f| redact_text(f, ctx.cwd, &mut state)).collect();
    let manifest = serde_json::json!({
        "schema_version": 1,
        "source_session_id": source_session_id,
        "created_at": created_at,
        "cwd": cwd_label,
        "git_head": git_head,
        "changed_files": changed,
        "artifacts": artifacts.iter().map(|(p, d)| serde_json::json!({"path": p, "description": d})).collect::<Vec<_>>(),
        "redactions": state.labels.iter().collect::<Vec<_>>(),
        "recommended_output": [
            "title",
            "problem summary",
            "reproduction/context",
            "proposed fix or implementation plan",
            "affected files",
            "tests to run",
            "uncertainty / remaining risks",
        ],
        "worker_prompt_path": "worker-prompt.md",
    });
    std::fs::write(&manifest_path, format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap_or_default())).map_err(|e| e.to_string())?;
    Ok(Prepared { manifest_path, worker_prompt_path })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red(text: &str) -> (String, Vec<&'static str>) {
        let mut s = Redactions::default();
        let out = redact_text(text, Path::new("/nonexistent-cwd"), &mut s);
        (out, s.labels.into_iter().collect())
    }

    /// 기대값은 원본 `redactContributionPrepText`를 bun으로 실제 실행한 출력이다(HOME은 겹치지 않는 경로).
    #[test]
    fn 원본_가림_규칙과_같다() {
        let cases: &[(&str, &str, &[&str])] = &[
        ("안녕 sk-abcdefghijklmnop1234 그리고 http://192.168.0.5/a", "안녕 [REDACTED_TOKEN] 그리고 [REDACTED_PRIVATE_ENDPOINT]", &["private_endpoints", "tokens"]),
        ("OPENAI_API_KEY=sk-abcdefghijklmnopqrstu", "OPENAI_API_KEY=[REDACTED_SECRET]", &["provider_keys", "tokens"]),
        ("Authorization: Bearer abc.def", "Authorization: [REDACTED_AUTH_HEADER]", &["auth_headers"]),
        ("Cookie: a=b; c=d", "Cookie: [REDACTED_COOKIE]", &["cookies"]),
        ("x AKIAABCDEFGHIJKLMNOP y", "x [REDACTED_AWS_KEY_ID] y", &["aws_keys"]),
        ("AKIAABCDEFGHIJKLMNOPQ", "AKIAABCDEFGHIJKLMNOPQ", &[]),
        ("<SessionToken>abcdefghij</SessionToken>", "<SessionToken>[REDACTED_SECRET]</SessionToken>", &["aws_keys"]),
        ("aws_secret_access_key = \"abcdefghij\"", "aws_secret_access_key=[REDACTED_SECRET]", &["aws_keys", "provider_keys"]),
        ("SessionToken: abcdefghijk", "SessionToken: [REDACTED_SECRET]", &["aws_keys"]),
        ("{\"SecretAccessKey\": \"abcdefghij\"}", "{\"SecretAccessKey\": \"[REDACTED_SECRET]\"}", &["aws_keys"]),
        ("ghp_abcdefghijklmnop 와 xoxb-123456789012", "[REDACTED_TOKEN] 와 [REDACTED_TOKEN]", &["tokens"]),
        ("짧은 sk-abc", "짧은 sk-abc", &[]),
        ("가sk-abcdefghijklmnop1234", "가[REDACTED_TOKEN]", &["tokens"]),
        ("{\"a\": \"{\\\"SessionToken\\\": \\\"abcdefghijkl\\\"}\"}", "{\"a\": \"{\\\"SessionToken\\\": \\\"[REDACTED_SECRET]\\\"}\"}", &["aws_keys"]),
        ("url https://localhost:3000/x) end", "url [REDACTED_PRIVATE_ENDPOINT]) end", &["private_endpoints"]),
        ("export AWS_SESSION_TOKEN='abcdefghijk'", "export AWS_SESSION_TOKEN=[REDACTED_SECRET]", &["aws_keys", "provider_keys"]),
        ("X-Amz-Security-Token: abcdefghijklm", "X-Amz-Security-Token: [REDACTED_SECRET]", &["aws_keys"]),
        ("Set-Cookie: sid=1\nnext", "Set-Cookie: [REDACTED_COOKIE]\nnext", &["cookies"]),
        ("<ns:SecretAccessKey>\n  abcdefghij\n</ns:SecretAccessKey>", "<ns:SecretAccessKey>[REDACTED_SECRET]</ns:SecretAccessKey>", &["aws_keys"]),
        ];
        for (input, want, labels) in cases {
            let (got, got_labels) = red(input);
            assert_eq!(&got, want, "입력 {input:?}");
            assert_eq!(&got_labels, labels, "입력 {input:?}");
        }
    }

    #[test]
    fn 긴_글은_utf16_단위로_자른다() {
        let text = "가".repeat(5);
        assert_eq!(limit_text(text, 3), "가가가\n\n[truncated 2 chars]");
    }
}

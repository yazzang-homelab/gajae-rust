//! 원본 `session-import/command.ts`: `/import-session` 슬래시 명령 표면(issue #3709).
//!
//!     /import-session <transcript-file> [--provider codex|claude]
//!
//! 파일 인자는 사용자가 명시적으로 고른 Codex rollout 기록·Claude Code 기록·claude.ai export다.
//! provider 감지는 자동이고 `--provider`는 좁히되 불일치하면 닫힌다(fail closed).

use std::path::Path;

use gjc_session::Paths;

use super::provider_service::{ImportRequest, format_import_error, import_provider_session_file};
use super::types::{ImportCompleted, ProviderId};

pub const IMPORT_SESSION_USAGE: &str = "Usage: /import-session <transcript-file> [--provider codex|claude]";

/// 원본 `ParsedImportSessionArgs`.
pub enum ParsedArgs {
    Ok { source_path: String, provider: Option<ProviderId> },
    Error(String),
}

/// 원본 `parseCommandArgs`(`utils/command-args.ts`): 따옴표는 같은 부호로만 닫히고 백슬래시 이스케이프는 없다.
fn parse_command_args(args: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quote: Option<char> = None;
    for c in args.chars() {
        match in_quote {
            Some(q) => {
                if c == q {
                    in_quote = None;
                } else {
                    current.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    in_quote = Some(c);
                } else if c == ' ' || c == '\t' {
                    if !current.is_empty() {
                        out.push(std::mem::take(&mut current));
                    }
                } else {
                    current.push(c);
                }
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// 원본 `parseImportSessionArgs`.
pub fn parse_import_session_args(args: &str) -> ParsedArgs {
    let tokens = parse_command_args(args);
    let mut provider: Option<ProviderId> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--provider" || token.starts_with("--provider=") {
            let value: Option<&str> = if token == "--provider" {
                index += 1;
                tokens.get(index).map(String::as_str)
            } else {
                Some(&token["--provider=".len()..])
            };
            let Some(value) = value.and_then(ProviderId::parse) else {
                return ParsedArgs::Error(format!("--provider must be codex or claude.\n{IMPORT_SESSION_USAGE}"));
            };
            if provider.is_some_and(|p| p != value) {
                return ParsedArgs::Error(format!("Conflicting --provider values.\n{IMPORT_SESSION_USAGE}"));
            }
            provider = Some(value);
            index += 1;
            continue;
        }
        if token.starts_with("--") {
            return ParsedArgs::Error(format!("Unknown option: {token}\n{IMPORT_SESSION_USAGE}"));
        }
        positional.push(token.clone());
        index += 1;
    }
    if positional.is_empty() {
        return ParsedArgs::Error(IMPORT_SESSION_USAGE.to_string());
    }
    if positional.len() > 1 {
        return ParsedArgs::Error(format!(
            "Expected exactly one transcript file; got {} arguments.\n{IMPORT_SESSION_USAGE}",
            positional.len()
        ));
    }
    ParsedArgs::Ok { source_path: positional.swap_remove(0), provider }
}

/// 원본 `SessionImportCommandOutcome`.
pub enum ImportOutcome {
    Imported(Box<ImportCompleted>),
    Error(String),
}

/// 원본 `runSessionImportCommand`: 텍스트/ACP 처리와 TUI 처리가 공유하는 비-UI 흐름.
/// 새 세션 파일로 가져오고, 표시/전환은 호출자가 정한다. 현재 세션은 절대 바꾸지 않는다.
pub fn run_session_import_command(args: &str, paths: &Paths, cwd: &Path) -> ImportOutcome {
    let parsed = parse_import_session_args(args);
    let ParsedArgs::Ok { source_path, provider } = parsed else {
        let ParsedArgs::Error(message) = parsed else { unreachable!() };
        return ImportOutcome::Error(message);
    };
    let request = ImportRequest { source_path: &source_path, provider, cwd, paths };
    match import_provider_session_file(&request) {
        Ok(result) => ImportOutcome::Imported(Box::new(result)),
        Err(e) => ImportOutcome::Error(format_import_error(&e)),
    }
}

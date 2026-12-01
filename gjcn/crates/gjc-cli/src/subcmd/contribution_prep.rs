//! `gjc contribute-pr`(별칭 `contribution-prep`) — 원본 `commands/contribution-prep.ts`.
//!
//! 대화 없이(`messages: []`) 현재 폴더의 비밀 가린 산출물을 쓰고 경로를 알린다. 원본처럼 `strict = false`라
//! 모르는 플래그·위치 인자는 버린다. 워커는 띄우지 않는다(원본 CLI도 `spawnWorker`를 넘기지 않는다).
//! 처리 안 된 오류는 원본 Bun의 첫 줄(`[Uncaught Exception] Error: …`)만 같게 낸다(스택·crash 기록 없음).

use super::{CliParseError, CommandDef, FlagDef, Io, parse};

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("contribute-pr", "Dump redacted context and prepare a fresh contribute-pr worker prompt");
    d.strict = false;
    d.flags = vec![
        FlagDef::string("source-session-id", "Source session id to record in the manifest"),
        FlagDef::string("artifact-root", "Directory where contribute-pr artifacts are written"),
    ];
    d.examples = vec!["gjc contribute-pr"];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let ctx = crate::contribution_prep::Context {
        session_id: parsed.flag_str("source-session-id").unwrap_or("cli"),
        cwd: &cwd,
        session_file: None,
        messages: &[],
        custom_instructions: None,
        artifact_root: parsed.flag_str("artifact-root"),
    };
    match crate::contribution_prep::prepare(&ctx) {
        Ok(result) => {
            io.println(&format!(
                "Contribution prep artifacts written.\nManifest: {}\nWorker prompt: {}\nSpawned worker: no",
                result.manifest_path.display(),
                result.worker_prompt_path.display()
            ));
        }
        Err(message) => {
            io.eprintln(&format!("\n[Uncaught Exception] Error: {message}"));
            io.code = 1;
        }
    }
    Ok(())
}

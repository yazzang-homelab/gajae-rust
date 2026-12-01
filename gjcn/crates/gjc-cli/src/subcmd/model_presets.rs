//! `gjc model-presets [ACTION] [REVISION] [--json]`. 원본 `commands/model-presets.ts`·`cli/model-presets-cli.ts`.
//!
//! 이식한 동작: `status`(인자 없을 때의 기본)와 잠금 아래 상태·제어 파일을 쓰는 `rollback`·`pin`·`unpin`·`disable`·`enable`.
//! 바꾼 뒤에는 원본처럼 상태를 다시 낸다. 상태와 쓰기는 `gjc_session::model_presets`(원본 `model-preset-registry.ts`)가 맡는다.
//! 이식하지 않은 동작: `refresh`(서명 레지스트리 내려받기). 아무것도 바꾸지 않고 실패(종료 1)로 알린다.
//! 처리 안 된 오류는 원본 Bun의 첫 줄(`[Uncaught Exception] Error: …`)만 같게 낸다(스택·crash 기록 없음).

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};
use gjc_session::Paths;

const ACTIONS: [&str; 7] = ["status", "refresh", "rollback", "pin", "unpin", "disable", "enable"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("model-presets", "Manage the signed model preset registry");
    d.args = vec![ArgDef::new("action", "Action").options(&ACTIONS), ArgDef::new("revision", "Accepted revision for pin or rollback")];
    d.flags = vec![FlagDef::boolean("json", "Output JSON")];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("status");
    if action == "refresh" {
        io.eprintln("model-presets refresh is not supported by this build.");
        io.code = 1;
        return Ok(());
    }
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            io.eprintln(&e);
            io.code = 1;
            return Ok(());
        }
    };
    let agent_dir = paths.agent_dir();
    let revision = || parse_revision(parsed.arg("revision"), action);
    use gjc_session::model_presets as registry;
    let changed = match action {
        "rollback" => revision().and_then(|r| registry::rollback(agent_dir, Some(r))),
        "pin" => revision().and_then(|r| registry::set_pin(agent_dir, Some(r))),
        "unpin" => registry::set_pin(agent_dir, None),
        "disable" => registry::set_disabled(agent_dir, true),
        "enable" => registry::set_disabled(agent_dir, false),
        _ => Ok(()),
    };
    if let Err(e) = changed {
        io.eprintln(&format!("\n[Uncaught Exception] Error: {e}"));
        io.code = 1;
        return Ok(());
    }
    let status = gjc_session::model_presets::status(paths.agent_dir());
    if parsed.flag_bool("json") == Some(true) {
        io.println(&status.to_string());
    } else {
        io.print(&gjc_session::model_presets::human_status(&status));
    }
    Ok(())
}

/// 원본 `parseRevision`: 숫자만으로 된 안전한 양의 정수.
fn parse_revision(value: Option<&str>, action: &str) -> Result<u64, String> {
    value
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|r| (1..=9_007_199_254_740_991).contains(r))
        .ok_or_else(|| format!("{action} requires a positive accepted revision."))
}

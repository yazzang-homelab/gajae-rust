//! `gjc model-presets [ACTION] [REVISION] [--json]`. 원본 `commands/model-presets.ts`·`cli/model-presets-cli.ts`.
//!
//! 이식한 동작: `status`(인자 없을 때의 기본)와 잠금 아래 상태·제어 파일을 쓰는 `rollback`·`pin`·`unpin`·`disable`·`enable`.
//! 바꾼 뒤에는 원본처럼 상태를 다시 낸다. 상태와 쓰기는 `gjc_session::model_presets`(원본 `model-preset-registry.ts`)가 맡는다.
//! 이식하지 않은 동작: `refresh`(서명 레지스트리 내려받기). 아무것도 바꾸지 않고 같은 오류 경계(종료 1, `--json`이면 `{ok:false,error}`)로 알린다.
//! #8276: 예상된 실패(깨진 캐시·받지 않은 판·잘못된 인자)는 스택·`[Uncaught Exception]` 없이 한 줄 오류(stderr) 또는
//! `--json`일 때 `{ ok: false, error }` JSON(stdout)을 내고 인자 오류는 2, 실행 실패는 1로 마친다.

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};
use gjc_session::Paths;

const ACTIONS: [&str; 7] = ["status", "refresh", "rollback", "pin", "unpin", "disable", "enable"];

enum PresetCmdError {
    /// 인자 오류(원본 `ModelPresetsArgsError`, 종료 코드 2).
    Usage(String),
    /// 런타임 오류(종료 코드 1).
    Runtime(String),
}

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("model-presets", "Manage the signed model preset registry");
    d.args = vec![ArgDef::new("action", "Action").options(&ACTIONS), ArgDef::new("revision", "Accepted revision for pin or rollback")];
    d.flags = vec![FlagDef::boolean("json", "Output JSON")];
    d
}

fn report_error(io: &mut Io, json: bool, err: PresetCmdError) {
    let (code, message) = match err {
        PresetCmdError::Usage(msg) => (2, msg),
        PresetCmdError::Runtime(msg) => (1, msg),
    };
    if json {
        io.println(&serde_json::json!({ "ok": false, "error": message }).to_string());
    } else {
        io.eprintln(&message);
    }
    io.code = code;
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("status");
    let json = parsed.flag_bool("json") == Some(true);
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            report_error(io, json, PresetCmdError::Runtime(e));
            return Ok(());
        }
    };
    run_for_agent_dir(paths.agent_dir(), action, parsed.arg("revision"), json, io);
    Ok(())
}

fn run_for_agent_dir(agent_dir: &std::path::Path, action: &str, revision_arg: Option<&str>, json: bool, io: &mut Io) {
    if action == "status" {
        write_status(agent_dir, json, io);
        return;
    }
    use gjc_session::model_presets as registry;
    let changed: Result<(), PresetCmdError> = match action {
        "refresh" => Err(PresetCmdError::Runtime("model-presets refresh is not supported by this build.".to_string())),
        "rollback" => parse_revision(revision_arg, "rollback").and_then(|r| registry::rollback(agent_dir, Some(r)).map_err(PresetCmdError::Runtime)),
        "pin" => parse_revision(revision_arg, "pin").and_then(|r| registry::set_pin(agent_dir, Some(r)).map_err(PresetCmdError::Runtime)),
        "unpin" => registry::set_pin(agent_dir, None).map_err(PresetCmdError::Runtime),
        "disable" => registry::set_disabled(agent_dir, true).map_err(PresetCmdError::Runtime),
        "enable" => registry::set_disabled(agent_dir, false).map_err(PresetCmdError::Runtime),
        _ => Ok(()),
    };
    if let Err(err) = changed {
        report_error(io, json, err);
        return;
    }
    write_status(agent_dir, json, io);
}

fn write_status(agent_dir: &std::path::Path, json: bool, io: &mut Io) {
    let status = gjc_session::model_presets::status(agent_dir);
    if json {
        io.println(&status.to_string());
    } else {
        io.print(&gjc_session::model_presets::human_status(&status));
    }
}

/// 원본 `parseRevision`: 숫자만으로 된 안전한 양의 정수(실패 시 usage exit 2).
fn parse_revision(value: Option<&str>, action: &str) -> Result<u64, PresetCmdError> {
    value
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|r| (1..=9_007_199_254_740_991).contains(r))
        .ok_or_else(|| PresetCmdError::Usage(format!("{action} requires a positive accepted revision.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_errors_exit_2_without_uncaught_exception_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut io = Io::default();
        run_for_agent_dir(dir.path(), "pin", Some("abc"), false, &mut io);
        assert_eq!(io.code, 2);
        assert_eq!(io.err.trim(), "pin requires a positive accepted revision.");
        assert!(!io.err.contains("[Uncaught Exception]"));

        let mut io_json = Io::default();
        run_for_agent_dir(dir.path(), "rollback", Some("0"), true, &mut io_json);
        assert_eq!(io_json.code, 2);
        assert!(io_json.err.is_empty());
        let parsed: serde_json::Value = serde_json::from_str(io_json.out.trim()).unwrap();
        assert_eq!(parsed, serde_json::json!({"ok": false, "error": "rollback requires a positive accepted revision."}));
    }

    #[test]
    fn runtime_errors_exit_1_with_json_or_clean_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let mut io = Io::default();
        run_for_agent_dir(dir.path(), "pin", Some("42"), false, &mut io);
        assert_eq!(io.code, 1);
        assert_eq!(io.err.trim(), "Cannot pin unaccepted registry revision 42.");
        assert!(!io.err.contains("[Uncaught Exception]"));

        let mut io_json = Io::default();
        run_for_agent_dir(dir.path(), "pin", Some("42"), true, &mut io_json);
        assert_eq!(io_json.code, 1);
        assert!(io_json.err.is_empty());
        let parsed: serde_json::Value = serde_json::from_str(io_json.out.trim()).unwrap();
        assert_eq!(parsed, serde_json::json!({"ok": false, "error": "Cannot pin unaccepted registry revision 42."}));

        // Refresh also routes through the clean error boundary.
        let mut io_refresh = Io::default();
        run_for_agent_dir(dir.path(), "refresh", None, true, &mut io_refresh);
        assert_eq!(io_refresh.code, 1);
        let parsed: serde_json::Value = serde_json::from_str(io_refresh.out.trim()).unwrap();
        assert_eq!(parsed["ok"], serde_json::json!(false));
    }

    #[test]
    fn status_reports_corrupt_primary_cleanly_with_exit_0() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("model-presets")).unwrap();
        std::fs::write(dir.path().join("model-presets/state.json"), "{broken").unwrap();
        let mut io = Io::default();
        run_for_agent_dir(dir.path(), "status", None, true, &mut io);
        assert_eq!(io.code, 0);
        let parsed: serde_json::Value = serde_json::from_str(io.out.trim()).unwrap();
        assert_eq!(parsed["cacheHealth"], "corrupt");
    }
}

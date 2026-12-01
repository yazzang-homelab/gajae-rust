//! `gjc update`의 네트워크 없는 부분. 원본 `commands/update.ts`.
//!
//! 옮긴 것: 명령 도움말, 인자 오류(알 수 없는 옵션·`action` 값 검사), `--channel` 값 검사(`Invalid --channel "x". Expected one of: stable, nightly.`, 종료 1).
//! 옮기지 않은 것(근거): 릴리스 조회·내려받기·설치 교체(`cli/update-cli.ts` 2311줄)는 GitHub/npm 네트워크와 설치 방식별 자기 교체를 쓰고,
//! 이 환경에서는 외부 네트워크 호출이 금지돼 같은 동작을 검증할 수 없다. 설치 방식 감지(`resolveUpdateTarget`)는 Bun 단독 실행 파일·npm·bun 전역 설치를 가르는 코드라
//! Rust 바이너리에는 해당하는 대상이 없다. 그래서 채널이 올바르면 `gjcn: update is not supported yet`(종료 2)로 끝낸다.

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};

const CHANNELS: &[&str] = &["stable", "nightly"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("update", "Check for and install updates");
    d.args = vec![ArgDef::new("action", "Internal post-update recovery action (update-recovery)").options(&["update-recovery"])];
    d.flags = vec![
        FlagDef::boolean("force", "Force update").char('f').default("false"),
        FlagDef::boolean("check", "Check for updates without installing").char('c').default("false"),
        FlagDef::string("channel", "Release channel to update from (stable or nightly); defaults to the startup.updateChannel setting"),
    ];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    if let Some(channel) = parsed.flag_str("channel")
        && !CHANNELS.contains(&channel)
    {
        io.eprintln(&format!("Invalid --channel \"{channel}\". Expected one of: {}.", CHANNELS.join(", ")));
        io.code = 1;
        return Ok(());
    }
    io.eprintln("gjcn: update is not supported yet");
    io.code = 2;
    Ok(())
}

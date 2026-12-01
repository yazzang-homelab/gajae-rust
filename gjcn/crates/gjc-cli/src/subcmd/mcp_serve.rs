//! `gjcn mcp-serve [sdk|coordinator|hermes] [--json] [--check] [--attach-only]`. 원본 `commands/mcp-serve.ts`.
//!
//! 옮긴 것: 인자·플래그 파싱(`strict = false`), 잘못된 server 이름 오류(종료 1, `--json`이면 JSON), `--check` 요약(sdk·coordinator/hermes 모두),
//! `--attach-only`(= `GJC_SDK_BROKER_AUTOSTART=0`), `mcp-serve sdk` stdio MCP 서버(`mcp_serve_sdk.rs`).
//! `coordinator`·`hermes` 서버는 `gjc-coordinator`의 S1 범위(카탈로그·읽기 도구·명시 거절)만 옮겼다. 거절 목록은 `gjc_coordinator::server`에 있다.

use gjc_sdk::SdkError;
use gjc_sdk::broker::{HEARTBEAT_TTL, read_broker_discovery};
use gjc_sdk_state::js::js_json;
use serde_json::{Value, json};

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};

use gjc_coordinator::contract::{PROTOCOL_VERSION as COORDINATOR_PROTOCOL_VERSION, SERVER_NAME as COORDINATOR_SERVER_NAME, TOOL_NAMES as COORDINATOR_TOOL_NAMES};

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("mcp-serve", "Serve GJC MCP compatibility bridges");
    d.strict = false;
    d.args = vec![ArgDef::new("server", "MCP server to run (sdk, coordinator, or hermes alias)")];
    d.flags = vec![
        FlagDef::boolean("json", "Emit machine-readable JSON").char('j').default("false"),
        FlagDef::boolean("check", "Validate server configuration and print a smoke summary").default("false"),
        FlagDef::boolean("attach-only", "Attach only to a live SDK broker; never start one (same as GJC_SDK_BROKER_AUTOSTART=0)").default("false"),
    ];
    d
}

/// 원본 `writeJson`: 들여쓰기 2칸 + 줄바꿈.
fn write_json(io: &mut Io, value: &Value) {
    io.println(&js_json(value, Some(2)));
}

/// 원본 `probeCoordinatorBrokerCheck`: 브로커 발견 파일을 읽어 상태만 알린다(브로커를 띄우지 않는다).
fn coordinator_broker_observation(agent_dir: &std::path::Path) -> (&'static str, Value) {
    match read_broker_discovery(agent_dir, HEARTBEAT_TTL) {
        Ok(Some(_)) => ("ready", Value::Null),
        Ok(None) => ("unavailable", json!("absent_or_invalid")),
        Err(error) => {
            let text = error.to_string();
            let reason = if text.contains("지원하지 않는 SDK 상태 버전") {
                "unsupported_state_version"
            } else if matches!(error, SdkError::Endpoint(_)) && (text.contains("(os error 13)") || text.contains("(os error 1)")) {
                "discovery_access_denied"
            } else {
                "discovery_read_failed"
            };
            ("error", json!(reason))
        }
    }
}

/// 원본 `buildCoordinatorCheckPayload`.
fn coordinator_check_payload(agent_dir: &std::path::Path) -> Value {
    let (status, reason) = coordinator_broker_observation(agent_dir);
    json!({
        "ok": true,
        "server": {"name": COORDINATOR_SERVER_NAME, "protocolVersion": COORDINATOR_PROTOCOL_VERSION},
        "readOnly": true,
        "tools": COORDINATOR_TOOL_NAMES,
        "catalog": {"ready": true, "reason": null},
        "broker": {
            "discovery_status": status,
            "reason": reason,
            "operational_ready": null,
            "bootstrap_supported": true,
            "bootstrap_attempted": false,
        },
    })
}

/// 코디네이터 읽기 도구가 브로커를 보장하고 발견 정보를 얻는 길(원본 `ensureBroker`). `gjcn sdk session`과 같은 정책(G1)이다.
struct CoordinatorBroker {
    agent_dir: std::path::PathBuf,
}

impl gjc_coordinator::broker_read::BrokerAccess for CoordinatorBroker {
    fn discovery(&self) -> Result<gjc_sdk::broker::BrokerDiscovery, gjc_coordinator::errors::Failure> {
        super::mcp_serve_sdk::ensure(&self.agent_dir).map_err(|error| gjc_coordinator::errors::to_broker_error(gjc_coordinator::errors::BrokerStage::Ensure, &error))
    }
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let server = parsed.arg("server").unwrap_or("");
    let json_out = parsed.flag_bool("json").unwrap_or(false);
    if !matches!(server, "coordinator" | "hermes" | "sdk") {
        if json_out {
            write_json(io, &json!({"ok": false, "reason": "unknown_mcp_serve_subcommand", "subcommand": server}));
        } else {
            io.eprintln(&format!("unknown_mcp_serve_subcommand:{server}"));
        }
        io.code = 1;
        return Ok(());
    }
    if parsed.flag_bool("attach-only").unwrap_or(false) {
        // SAFETY: 서버를 띄우기 전, 다른 스레드가 환경을 읽기 전에 한 번 설정한다.
        unsafe { std::env::set_var(gjc_sdk::broker::AUTOSTART_ENV, "0") };
    }
    let agent_dir = crate::sdk_cmd::resolve_agent_dir(None);
    if parsed.flag_bool("check").unwrap_or(false) {
        let sdk = server == "sdk";
        if !json_out {
            let (name, count) = if sdk { (super::mcp_serve_sdk::SERVER_NAME, super::mcp_serve_sdk::TOOL_NAMES.len()) } else { (COORDINATOR_SERVER_NAME, COORDINATOR_TOOL_NAMES.len()) };
            io.print(&format!("server: {name}\ntools: {count}\n"));
            return Ok(());
        }
        let payload = if sdk {
            json!({"ok": true, "server": {"name": super::mcp_serve_sdk::SERVER_NAME}, "readOnly": false, "tools": super::mcp_serve_sdk::TOOL_NAMES})
        } else {
            match &agent_dir {
                Some(dir) => coordinator_check_payload(dir),
                None => {
                    io.eprintln("gjcn: cannot resolve the agent directory");
                    io.code = 1;
                    return Ok(());
                }
            }
        };
        write_json(io, &payload);
        return Ok(());
    }
    if server == "sdk" {
        let Some(agent_dir) = agent_dir else {
            io.eprintln("gjcn: cannot resolve the agent directory");
            io.code = 1;
            return Ok(());
        };
        io.code = super::mcp_serve_sdk::run_stdio(&agent_dir);
        return Ok(());
    }
    let Some(agent_dir) = agent_dir else {
        io.eprintln("gjcn: cannot resolve the agent directory");
        io.code = 1;
        return Ok(());
    };
    io.code = gjc_coordinator::stdio::run_stdio(std::sync::Arc::new(CoordinatorBroker { agent_dir }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_args(args: &[&str]) -> Io {
        let d = def();
        let argv: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let mut io = Io::default();
        run(&d, &argv, &mut io).unwrap();
        io
    }

    #[test]
    fn unknown_server_is_rejected_with_exit_one() {
        let io = run_args(&["foo"]);
        assert_eq!((io.code, io.err.as_str(), io.out.as_str()), (1, "unknown_mcp_serve_subcommand:foo\n", ""));
        let io = run_args(&[]);
        assert_eq!((io.code, io.err.as_str()), (1, "unknown_mcp_serve_subcommand:\n"));
        let io = run_args(&["--json", "foo"]);
        assert_eq!(io.out, "{\n  \"ok\": false,\n  \"reason\": \"unknown_mcp_serve_subcommand\",\n  \"subcommand\": \"foo\"\n}\n");
    }

    #[test]
    fn check_summaries_follow_the_original_constants() {
        assert_eq!(run_args(&["sdk", "--check"]).out, "server: gjc-sdk-mcp\ntools: 4\n");
        assert_eq!(run_args(&["hermes", "--check"]).out, "server: gjc-coordinator-mcp\ntools: 23\n");
        // 알 수 없는 플래그는 `strict = false`라 무시한다.
        assert_eq!(run_args(&["sdk", "--bogus", "--check"]).out, "server: gjc-sdk-mcp\ntools: 4\n");
        let sdk: Value = serde_json::from_str(&run_args(&["sdk", "--check", "-j"]).out).unwrap();
        assert_eq!(sdk, json!({"ok": true, "server": {"name": "gjc-sdk-mcp"}, "readOnly": false, "tools": ["gjc_session_control", "gjc_session_query", "gjc_session_global", "gjc_session_list"]}));
    }

    #[test]
    fn coordinator_check_reports_an_absent_broker() {
        let dir = tempfile::tempdir().unwrap();
        let payload = coordinator_check_payload(dir.path());
        assert_eq!(payload["broker"]["discovery_status"], "unavailable");
        assert_eq!(payload["broker"]["reason"], "absent_or_invalid");
        assert_eq!(payload["tools"].as_array().map(Vec::len), Some(23));
    }
}

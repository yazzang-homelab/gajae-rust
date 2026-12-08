//! `gjcn coordinator [check|tools|doctor] [-j|--json]`. 원본 `commands/coordinator.ts`(1-130).
//!
//! `coordinator-mcp …`는 `mcp-serve coordinator …`로 바뀐다(원본 `cli-main.ts` 374-377, `subcmd::dispatch`).

use gjc_coordinator::contract::{PROTOCOL_VERSION, SERVER_NAME, TOOL_NAMES};
use gjc_coordinator::contract::MutationClass;
use gjc_coordinator::env::Env;
use gjc_coordinator::policy::build_config;
use gjc_coordinator::stdio::trusted_env;
use gjc_coordinator::webhook_config::parse_event_webhook_config;
use gjc_sdk_state::js::js_json;
use serde_json::{Value, json};

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("coordinator", "Inspect GJC coordinator MCP bridge contracts");
    d.strict = false;
    d.args = vec![ArgDef::new("action", "Action to run (check or tools)")];
    d.flags = vec![FlagDef::boolean("json", "Emit machine-readable JSON").char('j').default("false")];
    d
}

fn write_json(io: &mut Io, value: &Value) {
    io.println(&js_json(value, Some(2)));
}

fn check(id: &str, status: &str, detail: String) -> Value {
    json!({"id": id, "status": status, "detail": detail})
}

/// 원본 `coordinatorDoctorPayload`.
fn doctor_payload() -> Value {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let config = build_config(&Env::load(&cwd), &cwd);
    let mut checks = Vec::new();
    let roots: Vec<String> = config.allowed_roots.iter().map(|root| root.display().to_string()).collect();
    checks.push(if roots.is_empty() {
        check("workdir_roots", "fail", "GJC_COORDINATOR_MCP_WORKDIR_ROOTS is empty".into())
    } else {
        check("workdir_roots", "pass", roots.join(":"))
    });
    let sessions = config.mutation_classes.contains(&MutationClass::Sessions);
    checks.push(check("session_mutations", if sessions { "pass" } else { "fail" }, if sessions { "sessions mutation enabled" } else { "sessions mutation disabled" }.into()));
    checks.push(match &config.session_command {
        Some(command) => check("session_command", "pass", command.clone()),
        None => check("session_command", "warn", "GJC_COORDINATOR_MCP_SESSION_COMMAND is unset; registration can still reuse visible sessions".into()),
    });
    let (profile, repo) = (config.namespace.profile.as_deref(), config.namespace.repo.as_deref());
    checks.push(check(
        "namespace",
        if profile.is_some() && repo.is_some() { "pass" } else { "warn" },
        format!("profile={} repo={}", profile.unwrap_or("<unset>"), repo.unwrap_or("<unset>")),
    ));
    let credentials = trusted_env();
    checks.push(match parse_event_webhook_config(&|name| credentials.get(name)) {
        Ok(None) => check("event_webhook", "pass", "unset; coordinator behavior unchanged".into()),
        Ok(Some(parsed)) => {
            let scope = parsed.session_ids.as_ref().map(|ids| format!(" scoped to {} session(s)", ids.len())).unwrap_or_default();
            check("event_webhook", "pass", format!("opt-in webhook delivery enabled for {}{scope}", parsed.url))
        }
        Err(reason) => check("event_webhook", "fail", reason),
    });
    let ok = checks
        .iter()
        .all(|c| c.get("status").and_then(Value::as_str) != Some("fail"));
    json!({"ok": ok, "checks": checks})
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("check");
    let json_out = parsed.flag_bool("json").unwrap_or(false);
    if !matches!(action, "check" | "tools" | "doctor") {
        if json_out {
            write_json(io, &json!({"ok": false, "reason": "unknown_coordinator_subcommand", "subcommand": action}));
        } else {
            io.eprintln(&format!("unknown_coordinator_subcommand:{action}"));
        }
        io.code = 1;
        return Ok(());
    }
    if action == "doctor" {
        let doctor = doctor_payload();
        if json_out {
            write_json(io, &doctor);
            return Ok(());
        }
        io.print(&format!("ok: {}\n", doctor.get("ok").unwrap_or(&Value::Null)));
        for check in doctor.get("checks").and_then(Value::as_array).into_iter().flatten() {
            io.print(&format!(
                "{}\t{}\t{}\n",
                check.get("status").and_then(Value::as_str).unwrap_or(""),
                check.get("id").and_then(Value::as_str).unwrap_or(""),
                check.get("detail").and_then(Value::as_str).unwrap_or("")
            ));
        }
        return Ok(());
    }
    if json_out {
        let payload = if action == "tools" {
            json!({"ok": true, "tools": TOOL_NAMES})
        } else {
            json!({"ok": true, "server": {"name": SERVER_NAME, "protocolVersion": PROTOCOL_VERSION}, "readOnly": true, "tools": TOOL_NAMES})
        };
        write_json(io, &payload);
        return Ok(());
    }
    if action == "tools" {
        for tool in TOOL_NAMES {
            io.print(&format!("{tool}\n"));
        }
        return Ok(());
    }
    io.print(&format!("server: {SERVER_NAME}\nprotocol: {PROTOCOL_VERSION}\nreadOnly: true\ntools: {}\n", TOOL_NAMES.len()));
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
    fn check_tools_and_unknown_action() {
        assert_eq!(run_args(&[]).out, "server: gjc-coordinator-mcp\nprotocol: 2024-11-05\nreadOnly: true\ntools: 23\n");
        assert_eq!(run_args(&["tools"]).out.lines().count(), 23);
        let json: Value = serde_json::from_str(&run_args(&["tools", "-j"]).out).unwrap();
        assert_eq!(json["tools"].as_array().map(Vec::len), Some(23));
        let io = run_args(&["bogus"]);
        assert_eq!((io.code, io.err.as_str(), io.out.as_str()), (1, "unknown_coordinator_subcommand:bogus\n", ""));
        let io = run_args(&["bogus", "--json"]);
        assert_eq!((io.code, io.out.as_str()), (1, "{\n  \"ok\": false,\n  \"reason\": \"unknown_coordinator_subcommand\",\n  \"subcommand\": \"bogus\"\n}\n"));
    }

    #[test]
    fn doctor_payload_emits_expected_checks_and_coordinator_error_parity() {
        let io = run_args(&["doctor", "--json"]);
        assert_eq!(io.code, 0);
        let parsed: Value = serde_json::from_str(&io.out).unwrap();
        let ids: Vec<&str> = parsed["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["workdir_roots", "session_mutations", "session_command", "namespace", "event_webhook"]);

        // Wave 1 gjc-coordinator error parity verified reachable from gjc-cli
        assert!(gjc_coordinator::errors::public_message("legacy_lifecycle_ambiguous").contains("legacy lifecycle history"));
        assert!(gjc_coordinator::errors::is_transient_delegate_authority_failure(
            &json!({"ok": false, "error": {"code": "legacy_lifecycle_ambiguous"}})
        ));
        assert!(gjc_coordinator::errors::is_retirement_retryable(
            &json!({"ok": false, "error": {"code": "legacy_lifecycle_ambiguous"}})
        ));
    }
}

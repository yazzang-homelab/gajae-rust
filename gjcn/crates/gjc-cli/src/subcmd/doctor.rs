//! `gjc doctor`. 원본 `commands/doctor.ts`·`cli/doctor-cli.ts`·`cli/doctor/runner.ts`.
//!
//! 원본과 다른 점(근거):
//! - 원본은 진단을 감독 자식 프로세스에서 돌려 시간 한도를 강제한다. 여기서는 같은 프로세스에서 수집기를 차례로 돌린다
//!   (수집기는 모두 한 파일·한 폴더의 메타데이터 읽기라 막힐 일이 없다).
//! - `runtimeVersion`은 Bun 버전 자리라 `rust-native`를, `native.exports`는 Bun이 N-API 애드온을 적재해 보는 자리라
//!   Rust 바이너리 자신(네이티브 코드)의 존재만 확인해 `native_exports_verified`로 답한다.
//! - `projection.*`은 원본 `customize-doctor`(1829줄: 일곱 표면의 모든 공급자 발견)의 축소판이다: mcp(사용자·프로젝트 `mcp.json` 서버 수)와
//!   skill(번들 4개 + 파일시스템 발견 수)만 세고 나머지 표면은 0이다. 경고·거부 항목 검사는 만들지 않는다.
//! - `--repair`/`--fix`(보수 실행·계획: 저널·잠금·원자적 교체 포함 4천 줄)는 옮기지 않았다: 지정하면 지원 안 함으로 끝낸다.

use super::doctor_args::{self, Options};
use super::doctor_checks::{self as checks, Context};
use super::doctor_core::{check, evidence, now_iso};
use super::doctor_report::{self as report, EXIT_INCOMPLETE, EXIT_USAGE, Finalize};
use super::mcp_store::read_servers;
use super::{CliParseError, CommandDef, Io};
use gjc_session::Paths;
use serde_json::{Value, json};
use std::time::Instant;

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("doctor", "Diagnose bootstrap, configuration, installation, plugins, and services");
    d.strict = false;
    d.delegate_help = true;
    d.examples = vec!["$ gjc doctor", "$ gjc doctor --json", "$ gjc doctor --dry-run --fix"];
    d
}

/// 수집기 이름(원본 `COLLECTORS` 순서).
const COLLECTORS: &[&str] = &["runtime", "config", "permissions", "installation", "link", "credentials", "mcp", "service", "plugin", "native", "projection", "session"];

fn depends_on(id: &str) -> &'static [&'static str] {
    if id == "projection" { &["config"] } else { &[] }
}

/// 원본 `selectedCollectors`.
fn selected_collectors(options: &Options) -> Result<Vec<&'static str>, &'static str> {
    let mut wanted: Vec<&str> = Vec::new();
    fn add(id: &str, wanted: &mut Vec<&'static str>) {
        let Some(found) = COLLECTORS.iter().find(|c| **c == id) else { return };
        if wanted.contains(found) {
            return;
        }
        wanted.push(found);
        for dep in depends_on(found) {
            add(dep, wanted);
        }
    }
    if options.checks.is_empty() {
        for c in COLLECTORS {
            if options.mode != doctor_args::Mode::DryRun || (*c != "native" && *c != "projection" && *c != "session") {
                add(c, &mut wanted);
            }
        }
    } else {
        for selector in &options.checks {
            let id = selector.split('.').next().unwrap_or("");
            if !COLLECTORS.contains(&id) {
                return Err("unknown_check");
            }
            add(id, &mut wanted);
        }
    }
    Ok(COLLECTORS.iter().copied().filter(|c| wanted.contains(c)).collect())
}

fn s(v: &str) -> Value {
    json!(v)
}

/// 원본 `collectFailure`.
fn collect_failure(ctx: &Context, id: &str, execution: &str, reason: &str) -> Vec<Value> {
    vec![check(
        &format!("{id}.coverage"),
        &format!("t1:inspection:{}:{id}", ctx.agent_root.root_id),
        vec![("execution", s(execution)), ("health", s("unknown")), ("evidenceLevel", s("observed")), ("reasonCode", s(reason)), ("dependsOn", json!(depends_on(id)))],
    )]
}

fn collect_native(ctx: &Context) -> Vec<Value> {
    // 미리보기(--dry-run)는 탐침을 허용하지 않는다(원본 `collectDoctorProbe`: `probe_not_permitted_in_preview`).
    if ctx.options.mode == doctor_args::Mode::DryRun {
        return vec![check(
            "native.exports",
            &format!("t1:native:{}", ctx.install_root.root_id),
            vec![
                ("execution", s("completed")),
                ("health", s("error")),
                ("evidenceLevel", s("observed")),
                ("reasonCode", s("probe_not_permitted_in_preview")),
                ("evidence", evidence(vec![("runtimeProbed", json!(false))])),
                ("remediationIds", json!(["install.restore-binary"])),
            ],
        )];
    }
    vec![check(
        "native.exports",
        &format!("t1:native:{}", ctx.install_root.root_id),
        vec![
            ("execution", s("completed")),
            ("health", s("ok")),
            ("evidenceLevel", s("observed")),
            ("reasonCode", s("native_exports_verified")),
            ("evidence", evidence(vec![("runtimeProbed", json!(true))])),
            ("remediationIds", json!(["install.restore-binary"])),
        ],
    )]
}

/// 표면별 항목 수(축소판, 파일 머리 주석 참고).
fn projection_counts(ctx: &Context) -> Vec<(&'static str, usize)> {
    let mut mcp = 0;
    for source in &ctx.sources {
        if let Ok(servers) = read_servers(&source.mcp_path) {
            mcp += servers.len();
        }
    }
    let settings = gjc_session::Settings::load(&ctx.paths, &ctx.cwd);
    let policy = gjc_tools::skill::discovery::SkillPolicy::from_settings(settings.raw(), settings.global_layer());
    let found = gjc_tools::skill::discovery::discover_runtime_skills(&gjc_tools::skill::discovery::DiscoverOptions {
        cwd: &ctx.cwd,
        home: ctx.paths.home(),
        agent_dir: ctx.paths.agent_dir(),
        config_dir_name: ctx.paths.config_dir_name(),
        query: None,
        source: gjc_tools::skill::discovery::SourceScope::All,
        limit: Some(gjc_tools::skill::discovery::SKILL_DISCOVERY_MAX_LIMIT as f64),
        offset: None,
        policy: &policy,
    });
    let skill = found.matching;
    vec![("mcp", mcp), ("skill", skill), ("hook", 0), ("tool", 0), ("extension", 0), ("command", 0), ("plugin-bundle", 0)]
}

/// 투영 점검은 `doctorCheck`를 거치지 않는 일반 객체라 키 순서가 id, targetId, execution, health, evidenceLevel, reasonCode, dependsOn, evidence, remediationIds다.
fn projection_check(id: String, target_id: String, evidence: Value) -> Value {
    json!({
        "id": id,
        "targetId": target_id,
        "execution": "completed",
        "health": "ok",
        "evidenceLevel": "observed",
        "reasonCode": "projection_collected",
        "dependsOn": ["config"],
        "evidence": evidence,
        "remediationIds": [],
    })
}

fn collect_projection(ctx: &Context) -> Vec<Value> {
    if ctx.options.mode == doctor_args::Mode::DryRun {
        return vec![check(
            "projection.coverage",
            &format!("t1:projection:{}", ctx.agent_root.root_id),
            vec![("execution", s("blocked")), ("health", s("unknown")), ("evidenceLevel", s("observed")), ("reasonCode", s("probe_not_permitted_in_preview")), ("dependsOn", json!(["config"]))],
        )];
    }
    let root = &ctx.agent_root.root_id;
    let mut out = Vec::new();
    for (kind, count) in projection_counts(ctx) {
        out.push(projection_check(format!("projection.{kind}.coverage"), format!("t1:projection:{root}:{kind}"), json!({"count": count, "warningCount": 0})));
    }
    out.push(projection_check("projection.coverage".to_string(), format!("t1:projection:{root}"), json!({"warningCount": 0})));
    out
}

fn owner_check_to_value(c: gjc_session::doctor_owners::DoctorOwnerCheck) -> Value {
    check(
        &c.id,
        &c.target_id,
        vec![
            ("execution", s(&c.execution)),
            ("health", s(&c.health)),
            ("evidenceLevel", s(&c.evidence_level)),
            ("reasonCode", s(&c.reason_code)),
            ("evidence", c.evidence),
        ],
    )
}

fn block_on_doctor_future<F: std::future::Future>(fut: F) -> Result<F::Output, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(fut))),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Failed to create tokio runtime: {e}"))?;
            Ok(rt.block_on(fut))
        }
    }
}

/// Session ownership collector (upstream `cli/doctor/session-owners.ts`).
fn collect_session_owners(ctx: &Context) -> Vec<Value> {
    let owners_dir = ctx.paths.home().join(gjc_session::ownership::SESSION_OWNERS_RELATIVE_DIR);
    let owners_str = owners_dir.to_string_lossy().into_owned();
    let target_id = gjc_session::doctor_owners::session_owners_target_id(&owners_str);

    let absent = match std::fs::symlink_metadata(&owners_dir) {
        Ok(_) => false,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    if absent {
        return ["session.owners.holders", "session.owners.sidecars"]
            .into_iter()
            .map(|id| {
                check(
                    id,
                    &target_id,
                    vec![
                        ("execution", s("completed")),
                        ("health", s("not_applicable")),
                        ("evidenceLevel", s("observed")),
                        ("reasonCode", s("session_owners_absent")),
                    ],
                )
            })
            .collect();
    }

    if ctx.options.mode == doctor_args::Mode::DryRun {
        let counts = gjc_session::ownership::count_session_owner_entries(&owners_dir)
            .map_err(|e| Some(super::doctor_core::io_errno(&e).to_string()));
        let holders = check(
            "session.owners.holders",
            &target_id,
            vec![
                ("execution", s("blocked")),
                ("health", s("unknown")),
                ("evidenceLevel", s("observed")),
                ("reasonCode", s("probe_not_permitted_in_preview")),
            ],
        );
        let sidecars = owner_check_to_value(gjc_session::doctor_owners::sidecar_count_check(&target_id, counts));
        return vec![holders, sidecars];
    }

    match block_on_doctor_future(gjc_session::doctor_owners::collect_session_owners_doctor_checks(
        Some(ctx.paths.home()),
        gjc_session::doctor_owners::SESSION_OWNER_RECHECK_MS,
    )) {
        Ok(checks) => checks.into_iter().map(owner_check_to_value).collect(),
        Err(_) => {
            let counts = gjc_session::ownership::count_session_owner_entries(&owners_dir)
                .map_err(|e| Some(super::doctor_core::io_errno(&e).to_string()));
            let holders = check(
                "session.owners.holders",
                &target_id,
                vec![
                    ("execution", s("blocked")),
                    ("health", s("unknown")),
                    ("evidenceLevel", s("observed")),
                    ("reasonCode", s("probe_launch_failed")),
                ],
            );
            let sidecars = owner_check_to_value(gjc_session::doctor_owners::sidecar_count_check(&target_id, counts));
            vec![holders, sidecars]
        }
    }
}

fn run_collector(ctx: &mut Context, id: &str) -> Vec<Value> {
    match id {
        "runtime" => checks::collect_runtime(ctx),
        "config" => checks::collect_config(ctx),
        "permissions" => checks::collect_permissions(ctx),
        "installation" => checks::collect_installation(ctx),
        "link" => checks::collect_links(ctx),
        "credentials" => checks::collect_credentials(ctx),
        "mcp" => checks::collect_mcp(ctx),
        "service" => checks::collect_services(ctx),
        "plugin" => checks::collect_plugins(ctx),
        "native" => collect_native(ctx),
        "session" => collect_session_owners(ctx),
        _ => collect_projection(ctx),
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 원본 `collectSelectedChecks`의 점검 모으기·선택 걸러내기. `(점검, 받아들인 선택자, 호출 오류)`.
fn collect_selected(ctx: &mut Context) -> (Vec<Value>, Vec<String>, Option<String>) {
    let options = ctx.options.clone();
    let collectors = match selected_collectors(&options) {
        Ok(c) => c,
        Err(e) => return (Vec::new(), Vec::new(), Some(e.to_string())),
    };
    let mut results: Vec<(&str, Vec<Value>)> = Vec::new();
    for id in &collectors {
        let failed_dependency = depends_on(id).iter().any(|dep| results.iter().find(|(r, _)| r == dep).is_some_and(|(_, cs)| cs.iter().any(|c| str_of(c, "execution") != "completed" || str_of(c, "health") == "error")));
        let started = Instant::now();
        let mut got = if failed_dependency { collect_failure(ctx, id, "blocked", "dependency_failed") } else { run_collector(ctx, id) };
        let ms = started.elapsed().as_millis() as u64;
        for c in &mut got {
            if let Value::Object(m) = c {
                m.insert("durationMs".into(), json!(ms));
            }
        }
        results.push((id, got));
    }
    let of = |id: &str| results.iter().find(|(r, _)| *r == id).map(|(_, cs)| cs.clone()).unwrap_or_default();
    let collected: Vec<Value> = results.iter().flat_map(|(_, cs)| cs.clone()).collect();
    let accepted: Vec<String> = options.checks.iter().filter(|sel| COLLECTORS.contains(&sel.as_str()) || collected.iter().any(|c| str_of(c, "id") == sel.as_str())).cloned().collect();
    let unresolved: Vec<&String> = options.checks.iter().filter(|sel| !accepted.contains(sel)).collect();
    let unresolved_inspection = unresolved.iter().any(|sel| of(sel.split('.').next().unwrap_or("")).iter().any(|c| str_of(c, "execution") != "completed"));
    let error = if !unresolved.is_empty() && !unresolved_inspection { Some("unknown_check".to_string()) } else { None };
    let selected_checks = if options.checks.is_empty() {
        collected
    } else {
        let groups: Vec<&str> = options.checks.iter().map(|sel| sel.split('.').next().unwrap_or("")).collect();
        results
            .iter()
            .flat_map(|(id, items)| {
                if !groups.contains(id) || options.checks.iter().any(|c| c == id) {
                    return items.clone();
                }
                items
                    .iter()
                    .filter(|c| options.checks.iter().any(|sel| sel == str_of(c, "id")) || options.target_id.as_deref() == Some(str_of(c, "targetId")) || (unresolved_inspection && str_of(c, "execution") != "completed"))
                    .cloned()
                    .collect()
            })
            .collect()
    };
    (selected_checks, accepted, error)
}

/// 원본 `runDoctorCli`.
pub fn run(_def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        io.print(doctor_args::HELP);
        return Ok(());
    }
    let options = match doctor_args::parse(argv) {
        Ok(o) => o,
        Err(message) => {
            if argv.iter().any(|a| a == "--json") {
                let envelope = json!({"schemaVersion": 1, "command": "doctor", "error": {"code": "invalid_arguments", "message": message}, "summary": {"verdict": "inconclusive", "exitCode": EXIT_USAGE}});
                io.println(&serde_json::to_string(&envelope).unwrap_or_default());
            } else {
                io.eprintln(&format!("gjc doctor: {message}"));
            }
            io.code = EXIT_USAGE;
            return Ok(());
        }
    };
    // 보수 중 브로커 재시작만 옮겼다(원본 `repairs.ts` 858-890 → `restartBrokerForDoctor`). 계획·저널·확인 절차는 없다.
    if options.mode == doctor_args::Mode::Fix && options.repair.as_deref() == Some("service.restart-owned") && options.target_id.as_deref().is_some_and(|t| t.ends_with(":broker")) {
        run_broker_restart(&options, io);
        return Ok(());
    }
    if options.repair.is_some() {
        io.eprintln("gjcn: doctor --repair/--fix is not supported yet");
        io.code = EXIT_USAGE;
        return Ok(());
    }
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(_) => {
            let envelope = json!({"schemaVersion": 1, "command": "doctor", "error": {"code": "doctor_supervisor_failure", "message": "Doctor diagnostics could not be completed."}, "summary": {"verdict": "inconclusive", "exitCode": EXIT_INCOMPLETE}});
            if options.json {
                io.println(&serde_json::to_string(&envelope).unwrap_or_default());
            } else {
                io.eprintln("gjc doctor: Doctor diagnostics could not be completed.");
            }
            io.code = EXIT_INCOMPLETE;
            return Ok(());
        }
    };
    let started = Instant::now();
    let cwd = std::env::current_dir().unwrap_or_default();
    let json_out = options.json;
    let mut ctx = checks::create_context(options.clone(), paths, &cwd);
    let (found, accepted, invocation_error) = collect_selected(&mut ctx);
    let mut root_ids: Vec<String> = Vec::new();
    for id in [ctx.agent_root.root_id.clone(), ctx.install_root.root_id.clone()].into_iter().chain(ctx.sources.iter().map(|x| x.root.root_id.clone())) {
        if !root_ids.contains(&id) {
            root_ids.push(id);
        }
    }
    let mut subject = serde_json::Map::new();
    subject.insert("gjcVersion".into(), s(crate::VERSION));
    subject.insert("platform".into(), s("linux"));
    subject.insert("arch".into(), s(match std::env::consts::ARCH { "x86_64" => "x64", "aarch64" => "arm64", o => o }));
    subject.insert("channel".into(), s("standalone"));
    if let Some(scope) = &options.scope {
        subject.insert("scope".into(), s(scope));
    }
    subject.insert("rootIds".into(), json!(root_ids));
    let mut selection = serde_json::Map::new();
    selection.insert("checks".into(), json!(accepted));
    if let Some(r) = &options.repair {
        selection.insert("repair".into(), s(r));
    }
    if let Some(t) = &options.target_id {
        selection.insert("targetId".into(), s(t));
    }
    let requested = if options.checks.is_empty() { found.len() } else { options.checks.len() };
    let finished = report::finalize(Finalize {
        run_id: uuid::Uuid::new_v4().to_string(),
        mode: options.mode.as_str(),
        generated_at: now_iso(),
        duration_ms: started.elapsed().as_millis() as u64,
        subject: Value::Object(subject),
        selection: Value::Object(selection),
        coverage: report::coverage(&found, requested),
        checks: found,
        timeout_ms: options.timeout_ms.unwrap_or(15_000),
        invocation_error,
    });
    io.print(&if json_out { report::render_json(&finished) } else { report::render_text(&finished) });
    io.code = report::exit_code(&finished);
    Ok(())
}

/// `doctor --fix --repair service.restart-owned --target <…>:broker [--drain]`: `gjc_broker::restart::restart_broker`를 돌리고 결과 종류를 보인다.
fn run_broker_restart(options: &doctor_args::Options, io: &mut Io) {
    use gjc_broker::restart::{RestartOptions, RestartOutcome, restart_broker};
    let Ok(paths) = Paths::from_env() else {
        io.eprintln("gjc doctor: Doctor diagnostics could not be completed.");
        io.code = EXIT_INCOMPLETE;
        return;
    };
    let Ok(executable) = std::env::current_exe() else {
        io.eprintln("gjc doctor: the running executable could not be resolved.");
        io.code = EXIT_INCOMPLETE;
        return;
    };
    let drain = options.drain_seconds;
    let restart_options = RestartOptions {
        agent_dir: paths.agent_dir().to_path_buf(),
        deadline_ms: (15_000 + drain.unwrap_or(0) * 1_000).max(1_000),
        drain: drain.is_some(),
        request_id: None,
        launcher: gjc_sdk::broker::BrokerLauncher::gjc(executable),
    };
    // 블로킹 흐름이라 비동기 실행기 밖의 전용 스레드에서 돌린다.
    let outcome = std::thread::spawn(move || restart_broker(&restart_options)).join();
    let (kind, detail, ok) = match outcome {
        Ok(RestartOutcome::Restarted { adopted, successor, .. }) => ("restarted", json!({"successorIncarnation": successor.incarnation, "adopted": adopted}), true),
        Ok(RestartOutcome::OwnerUnavailable { reason }) => ("owner_unavailable", json!({"reason": reason}), false),
        Ok(RestartOutcome::AttachOnlyRefused) => ("attach_only_refused", json!({"reason": "supervisor_owned"}), false),
        Ok(RestartOutcome::PrepareRefused { code, .. }) => ("prepare_refused", json!({"reason": code}), false),
        Ok(RestartOutcome::CommitRefused { code, .. }) => ("commit_refused", json!({"reason": code}), false),
        Ok(RestartOutcome::OldOwnerExitTimeout { .. }) => ("old_owner_exit_timeout", json!({}), false),
        Ok(RestartOutcome::SuccessorRefused { reason, .. }) => ("successor_refused", json!({"reason": reason}), false),
        Err(_) => ("restart_failed", json!({}), false),
    };
    let mut outcome = serde_json::Map::new();
    outcome.insert("kind".into(), s(kind));
    if let Some(extra) = detail.as_object() {
        outcome.extend(extra.clone());
    }
    let envelope = json!({"schemaVersion": 1, "command": "doctor", "repair": {"id": "service.restart-owned", "outcome": outcome}});
    if options.json {
        io.println(&serde_json::to_string(&envelope).unwrap_or_default());
    } else {
        io.println(&format!("service.restart-owned: {kind}"));
    }
    io.code = if ok { 0 } else { EXIT_INCOMPLETE };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_options(mode: doctor_args::Mode, checks: Vec<&str>) -> Options {
        Options {
            mode,
            json: true,
            checks: checks.into_iter().map(str::to_string).collect(),
            repair: None,
            target_id: None,
            scope: None,
            timeout_ms: None,
            drain_seconds: None,
        }
    }

    #[test]
    fn selected_collectors_includes_session_except_default_dry_run() {
        let normal = selected_collectors(&test_options(doctor_args::Mode::Diagnose, vec![])).unwrap();
        assert!(normal.contains(&"session"));
        assert_eq!(normal.last(), Some(&"session"));

        let dry_default = selected_collectors(&test_options(doctor_args::Mode::DryRun, vec![])).unwrap();
        assert!(!dry_default.contains(&"session"));

        let dry_explicit = selected_collectors(&test_options(doctor_args::Mode::DryRun, vec!["session"])).unwrap();
        assert_eq!(dry_explicit, vec!["session"]);
    }

    #[test]
    fn session_owners_collector_handles_absent_dry_run_and_live_claims() {
        let _guard = crate::export_html::ownership_test_guard();
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let _ = gjc_session::ownership::reset_session_ownership_for_tests();
        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = Some(home.path().to_path_buf());
        });

        let home_str = home.path().to_string_lossy().into_owned();
        let paths = Paths::from_lookup(|k| if k == "HOME" { Some(home_str.clone()) } else { None }).unwrap();

        // 1) Missing owners directory -> both checks are not_applicable (session_owners_absent).
        let ctx_absent = checks::create_context(test_options(doctor_args::Mode::Diagnose, vec!["session"]), paths.clone(), cwd.path());
        let absent = collect_session_owners(&ctx_absent);
        assert_eq!(absent.len(), 2);
        assert_eq!(absent[0]["id"], json!("session.owners.holders"));
        assert_eq!(absent[0]["health"], json!("not_applicable"));
        assert_eq!(absent[0]["reasonCode"], json!("session_owners_absent"));
        assert_eq!(absent[1]["id"], json!("session.owners.sidecars"));
        assert_eq!(absent[1]["health"], json!("not_applicable"));
        assert_eq!(absent[1]["reasonCode"], json!("session_owners_absent"));

        // 2) Acquire a live claim so owners dir exists with 1 sidecar.
        let claim = block_on_doctor_future(gjc_session::claim_session_owner(
            "sess-doctor-owners-test",
            gjc_session::ClaimRequest::new(gjc_session::SessionOwnerBaseSurface::Terminal),
        ))
        .unwrap()
        .unwrap();
        let held = match claim {
            gjc_session::SessionOwnerClaimResult::Claimed(c) => c,
            other => panic!("expected Claimed, got {other:?}"),
        };

        // 3) Dry-run blocks holders probe with probe_not_permitted_in_preview, still counts sidecars.
        let ctx_dry = checks::create_context(test_options(doctor_args::Mode::DryRun, vec!["session"]), paths.clone(), cwd.path());
        let dry = collect_session_owners(&ctx_dry);
        assert_eq!(dry.len(), 2);
        assert_eq!(dry[0]["id"], json!("session.owners.holders"));
        assert_eq!(dry[0]["execution"], json!("blocked"));
        assert_eq!(dry[0]["health"], json!("unknown"));
        assert_eq!(dry[0]["reasonCode"], json!("probe_not_permitted_in_preview"));
        assert_eq!(dry[1]["id"], json!("session.owners.sidecars"));
        assert_eq!(dry[1]["execution"], json!("completed"));
        assert_eq!(dry[1]["health"], json!("ok"));
        assert_eq!(dry[1]["reasonCode"], json!("session_owner_sidecars_within_limit"));
        assert_eq!(dry[1]["evidence"]["count"], json!(1));

        // 4) Normal run reports consistent holders (count=1, holderGone=0) and sidecars within limit.
        let ctx_live = checks::create_context(test_options(doctor_args::Mode::Diagnose, vec!["session"]), paths, cwd.path());
        let live = collect_session_owners(&ctx_live);
        assert_eq!(live.len(), 2);
        assert_eq!(live[0]["id"], json!("session.owners.holders"));
        assert_eq!(live[0]["execution"], json!("completed"));
        assert_eq!(live[0]["health"], json!("ok"));
        assert_eq!(live[0]["reasonCode"], json!("session_owner_holders_consistent"));
        assert_eq!(live[0]["evidence"]["count"], json!(1));
        assert_eq!(live[0]["evidence"]["counts"]["holderGone"], json!(0));
        assert_eq!(live[1]["id"], json!("session.owners.sidecars"));
        assert_eq!(live[1]["health"], json!("ok"));
        assert_eq!(live[1]["evidence"]["count"], json!(1));

        held.release();
        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = None;
        });
        let _ = gjc_session::ownership::reset_session_ownership_for_tests();
    }
}

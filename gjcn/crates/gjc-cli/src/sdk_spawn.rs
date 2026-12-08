//! `gjc sdk spawn`(원본 `sdk/cli/master-cli.ts`): 살아 있는 지역 대화형 마스터 세션 안에서만 쓸 수 있는
//! 과업을 넣은 자식 세션 만들기. 마스터의 Bash 도구가 strict `gjc sdk spawn` 명령에만 1회 권한을 심고
//! (`GJC_MASTER_CAPABILITY`·`GJC_MASTER_OWNER_SESSION_ID`), 브로커는 그 권한을 지금 유효한 호스트 증명에 대조한다.
//! 출력 경로에는 과업이나 권한 값이 나오지 않는다(원본 `safeSpawnRender`의 허용 목록 투영).

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::sdk_failure::{self, Failure, Kind, Proof, Rendered};
use crate::sdk_scan::{Operation, Scan};
use gjc_sdk::broker::{BrokerClient, EnsureOptions};
use gjc_sdk_state::index::{IndexedSession, SessionIndex};

/// 원본 `SPAWN_TIMEOUT_MS`.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(120);

type Res<T> = Result<T, Failure>;

fn usage() -> Failure {
    Failure {
        kind: Kind::Usage,
        proof: Some(Proof::PreEffect),
        references: vec![],
        diagnostics: vec![],
        session_close: false,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 원본 `SdkMasterCliError`(코드별 종료 번호: 사용법은 2, 마스터 문맥은 1).
fn master_failure(code: &str) -> Failure {
    sdk_failure::sdk_failure(code, None, Some(Proof::PreEffect))
}

fn transport_failure(e: &gjc_sdk::SdkError, idempotency_key: &str) -> Failure {
    let code = match e {
        gjc_sdk::SdkError::Connect(_) | gjc_sdk::SdkError::Endpoint(_) | gjc_sdk::SdkError::Protocol(_) => "unavailable",
        gjc_sdk::SdkError::Timeout => "timeout",
        gjc_sdk::SdkError::Closed => "connection_closed",
        gjc_sdk::SdkError::Uncertain(_) => "uncertain_after_send",
        gjc_sdk::SdkError::Rejected { code, .. } => code.as_str(),
    };
    let mut failure = sdk_failure::sdk_failure(code, None, None);
    failure.references.push(("idempotencyKey", idempotency_key.to_string()));
    failure
}

// ───────── 에폭 해석(원본 `selectNewestMasterAttestationEpoch`·`indexAttestationEpoch`) ─────────

fn process_identity(row: &IndexedSession) -> Option<String> {
    row.host_incarnation.as_ref().or(row.process_incarnation.as_ref()).and_then(Value::as_str).map(str::to_string)
}

fn same_attestation(left: &Value, right: &Value) -> bool {
    ["version", "ownerSessionId", "launchPid", "launchProcessIncarnation", "role", "attestationEpoch"].iter().all(|k| left.get(k) == right.get(k))
}

/// 원본 `selectNewestMasterAttestationEpoch`: 소유 세션의 보관 행 중 가장 새 마스터 증명의 에폭.
/// `indexSeq`가 큰 행이 새 것이고, 유효 등록은 같은 프로세스의 세대 0 직접 행이 채택한 증명이어야 한다.
fn newest_attestation_epoch(rows: &[IndexedSession], owner_session_id: &str) -> Option<String> {
    let has_direct = |effective: &IndexedSession| -> bool {
        let Some(effective_role) = effective.master_role.as_ref() else { return false };
        rows.iter().any(|row| {
            let Some(row_role) = row.master_role.as_ref() else { return false };
            row.session_id == effective.session_id
                && row.endpoint_generation == 0.0
                && row.pid == effective_role.get("launchPid").and_then(Value::as_f64).unwrap_or(f64::NAN)
                && process_identity(row)
                    == effective_role
                        .get("launchProcessIncarnation")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                && same_attestation(row_role, effective_role)
        })
    };
    let mut newest: Option<(f64, String)> = None;
    for row in rows {
        if !(row.index_seq.is_finite()
            && row.index_seq.fract() == 0.0
            && row.index_seq.abs() <= 9_007_199_254_740_991.0)
        {
            continue;
        }
        let Some(attestation) = row.master_role.as_ref() else { continue };
        let epoch = attestation.get("attestationEpoch").and_then(Value::as_str).unwrap_or_default();
        let ok = attestation.get("version") == Some(&json!(2))
            && attestation.get("role").and_then(Value::as_str) == Some("master")
            && attestation.get("ownerSessionId").and_then(Value::as_str) == Some(owner_session_id)
            && row.endpoint_generation > 0.0
            && row.live
            && !row.terminal
            && !row.terminal_uncertain
            && !row.ambiguous
            && attestation.get("launchPid").and_then(Value::as_f64) == Some(row.pid)
            && attestation.get("launchProcessIncarnation").and_then(Value::as_str).map(str::to_string) == process_identity(row)
            && has_direct(row)
            && !epoch.is_empty()
            && epoch.len() <= 512
            && epoch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !ok {
            continue;
        }
        if newest.as_ref().is_none_or(|(seq, _)| row.index_seq > *seq) {
            newest = Some((row.index_seq, epoch.to_string()));
        }
    }
    newest.map(|(_, epoch)| epoch)
}

/// 원본 `indexAttestationEpoch`: 색인을 열어 소유 세션의 최신 증명 에폭을 읽는다.
fn index_attestation_epoch(agent_dir: &std::path::Path, owner_session_id: &str) -> Option<String> {
    let mut index = SessionIndex::new(agent_dir).ok()?;
    index.replay().ok()?;
    newest_attestation_epoch(&index.list_session_identities(None), owner_session_id)
}

// ───────── 출력(원본 `safeSpawnRender`·`renderSpawnTable`) ─────────

fn record(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn opaque(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 512)
}

/// 원본 `safeSpawnText`: 한 줄 표시로 다듬고 512칸으로 자른다.
fn safe_text(value: &str) -> String {
    let cleaned: String = value.replace('\t', "    ").chars().map(|c| if c == '\u{2028}' || c == '\u{2029}' { ' ' } else { c }).collect();
    gjc_tui::utils::truncate_to_width(&gjc_ui::js::sanitize_status_text(&cleaned), 512, gjc_tui::text::Ellipsis::Unicode, false)
}

/// 원본 `safeSpawnRender`의 성공 봉투(`{code, claimId?, sessionId?, substrateKind?, seed?{…}}`).
fn spawn_rendered(result: &Map<String, Value>) -> Value {
    let mut rendered = Map::new();
    rendered.insert("code".into(), json!(opaque(result.get("code")).unwrap_or("spawn_accepted")));
    for (key, name) in [("claimId", "claimId"), ("sessionId", "sessionId"), ("substrateKind", "substrateKind")] {
        if let Some(v) = opaque(result.get(key)) {
            rendered.insert(name.into(), json!(v));
        }
    }
    if let Some(seed) = result.get("seed").and_then(Value::as_object) {
        let mut out = Map::new();
        for key in ["phase", "clientRef", "commandId", "turnId", "status"] {
            if let Some(v) = opaque(seed.get(key)) {
                out.insert(key.into(), json!(v));
            }
        }
        rendered.insert("seed".into(), Value::Object(out));
    }
    Value::Object(rendered)
}

/// 원본 `safeSpawnRender`의 실패 봉투: 오류 참조 + 결과·씨드 참조 + 멱등 키.
fn spawn_failure(response: &Value, idempotency_key: &str) -> Failure {
    let error = record(response).and_then(|o| o.get("error"));
    let code = error.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("operation_failed");
    let mut failure = sdk_failure::sdk_failure(code, error, None);
    for value in [record(response).and_then(|o| o.get("result")), record(response).and_then(|o| o.get("result")).and_then(|r| r.get("seed"))] {
        if let Some(object) = value.filter(|v| v.is_object()) {
            let mut extra = sdk_failure::sdk_failure("operation_failed", Some(object), None);
            failure.references.append(&mut extra.references);
        }
    }
    failure.references.push(("idempotencyKey", idempotency_key.to_string()));
    failure
}

/// 원본 `renderSpawnTable`.
fn render_table(rendered: &Value) -> String {
    let mut lines = vec![format!("Result: {}", safe_text(rendered.get("code").and_then(Value::as_str).unwrap_or_default()))];
    for (key, label) in [("claimId", "Claim"), ("sessionId", "Child session"), ("substrateKind", "Substrate")] {
        if let Some(v) = rendered.get(key).and_then(Value::as_str) {
            lines.push(format!("{label}: {}", safe_text(v)));
        }
    }
    if let Some(v) = rendered.pointer("/seed/phase").and_then(Value::as_str) {
        lines.push(format!("Seed phase: {}", safe_text(v)));
    }
    if let Some(v) = rendered.pointer("/seed/status").and_then(Value::as_str) {
        lines.push(format!("Seed status: {}", safe_text(v)));
    }
    lines.join("\n")
}

// ───────── 실행(원본 `runSdkSpawn`) ─────────

fn execute(op: &Operation) -> Res<(Value, String)> {
    let Some(cwd) = op.str("cwd").filter(|v| !v.is_empty()) else { return Err(usage()) };
    let Some(prompt) = op.str("prompt").filter(|v| !v.is_empty()) else { return Err(usage()) };
    // 원본 `master_context_required`: 두 환경이 없으면 이 명령은 마스터 세션 바깥이다.
    let capability = std::env::var(gjc_tools::bash::MASTER_CAPABILITY_ENV).ok().filter(|v| !v.is_empty());
    let owner = std::env::var(gjc_tools::bash::MASTER_OWNER_SESSION_ENV).ok().filter(|v| !v.is_empty());
    let (Some(capability), Some(owner)) = (capability, owner) else {
        return Err(master_failure("master_context_required"));
    };
    let agent_dir = match op.str("agent-dir") {
        Some(dir) => PathBuf::from(dir),
        None => gjc_session::Paths::from_env()
            .map(|p| p.agent_dir().to_path_buf())
            .map_err(|_| Failure {
                kind: Kind::OperationFailed,
                proof: None,
                references: vec![],
                diagnostics: vec![],
                session_close: false,
            })?,
    };
    let Some(attestation_epoch) = index_attestation_epoch(&agent_dir, &owner) else {
        return Err(master_failure("master_context_required"));
    };
    let idempotency_key = op.str("idempotency-key").filter(|v| !v.is_empty()).map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // 원본 `dispatchSpawnGlobal`: 브로커를 보장하고 global `session.spawn` 하나를 보낸다.
    // `--attach-only`는 이 호출의 `GJC_SDK_BROKER_AUTOSTART=0`과 같다(원본 `commands/sdk.ts` 1693).
    let mut options = EnsureOptions::new(&agent_dir);
    let can_autostart = if op.has("attach-only") {
        // SAFETY: 이 프로세스는 짧은 CLI라 환경을 바꾸는 스레드가 없다.
        unsafe { std::env::set_var("GJC_SDK_BROKER_AUTOSTART", "0") };
        false
    } else if gjc_broker::guard_operational_dir(&agent_dir).is_ok()
        && let Ok(exe) = std::env::current_exe()
    {
        options = options.launcher(gjc_sdk::broker::BrokerLauncher::gjc(exe));
        true
    } else {
        false
    };
    let started_at_ms = now_ms();
    let discovery = gjc_sdk::broker::ensure_broker(&options).map_err(|_| {
        if can_autostart
            && let Some(info) = sdk_failure::detect_broker_lock_refusal(&agent_dir, None, Some(started_at_ms))
        {
            return sdk_failure::broker_lock_refusal_failure(
                info,
                Some(&json!({"idempotencyKey": idempotency_key})),
            );
        }
        Failure {
            kind: Kind::OperationFailed,
            proof: None,
            references: vec![("idempotencyKey", idempotency_key.clone())],
            diagnostics: vec![],
            session_close: false,
        }
    })?;
    let mut input = json!({
        "task": prompt,
        "masterCapability": capability,
        "ownerSessionId": owner,
        "attestationEpoch": attestation_epoch,
        "cwd": git_resolve(cwd),
    });
    if let Some(obj) = input.as_object_mut() {
        if let Some(model) = op.str("model") {
            obj.insert("modelId".into(), json!(model));
        }
        if let Some(profile) = op.str("profile") {
            obj.insert("modelPreset".into(), json!(profile));
        }
    }
    let mut broker = BrokerClient::connect(&discovery, Duration::from_secs(10)).map_err(|e| transport_failure(&e, &idempotency_key))?;
    let response = broker.request_frame("session.spawn", input, Some(&idempotency_key), SPAWN_TIMEOUT);
    broker.close();
    let response = response.map_err(|e| transport_failure(&e, &idempotency_key))?;
    if response.get("ok") == Some(&Value::Bool(true))
        && let Some(result) = response.get("result").and_then(Value::as_object)
    {
        let rendered = spawn_rendered(result);
        let out = if op.json { rendered.to_string() } else { render_table(&rendered) };
        return Ok((rendered, out));
    }
    Err(spawn_failure(&response, &idempotency_key))
}

// ───────── 프로세스 내 직접 spawn(원본 `tools/bash.ts`의 `#runDirectMasterSpawn`) ─────────

/// 원본 `SdkSpawnArgs`(`--cwd/--prompt/--model/--profile/--idempotency-key/--json`).
struct DirectArgs {
    cwd: Option<String>,
    prompt: Option<String>,
    model: Option<String>,
    profile: Option<String>,
    idempotency_key: Option<String>,
    json: bool,
}

/// 원본 `path.resolve(commandCwd, args.cwd)`: `--cwd`가 상대면 명령 작업 폴더에 붙인다(`..`·`.`도 그대로 접는다).
fn resolve_against(base: &std::path::Path, rel: &str) -> String {
    use std::path::Component;
    let mut parts: Vec<std::ffi::OsString> = if std::path::Path::new(rel).is_absolute() { Vec::new() } else { base.components().filter_map(|c| if let Component::Normal(p) = c { Some(p.to_os_string()) } else { None }).collect() };
    for comp in std::path::Path::new(rel).components() {
        match comp {
            Component::Normal(p) => parts.push(p.to_os_string()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    format!("/{}", parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/"))
}

/// 원본 `parseDirectSdkSpawnArgs`: strict 토큰을 인자로 푼다. 오류 문구는 원본 `ToolError` 그대로다.
fn parse_direct_args(tokens: &[String]) -> Result<DirectArgs, String> {
    let mut args = DirectArgs { cwd: None, prompt: None, model: None, profile: None, idempotency_key: None, json: false };
    let mut index = 3;
    while let Some(token) = tokens.get(index) {
        index += 1;
        if token == "--json" {
            args.json = true;
            continue;
        }
        let (name, inline) = match token.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (token.clone(), None),
        };
        let value = match inline {
            Some(v) => v,
            None => {
                let v = tokens.get(index).cloned().unwrap_or_default();
                index += 1;
                v
            }
        };
        if value.is_empty() {
            return Err(format!("Master spawn flag {name} requires a value."));
        }
        match name.as_str() {
            "--cwd" => args.cwd = Some(value),
            "--prompt" => args.prompt = Some(value),
            "--model" => args.model = Some(value),
            "--profile" => args.profile = Some(value),
            "--idempotency-key" => args.idempotency_key = Some(value),
            "--agent-dir" => return Err("Master spawn cannot override the session agent directory.".into()),
            _ => return Err(format!("Unsupported master spawn flag: {name}")),
        }
    }
    Ok(args)
}

/// 원본 `BashTool.#runDirectMasterSpawn`: strict `gjc sdk spawn`을 셸 없이 이 프로세스에서 실행한다.
/// 던지는 오류는 원본 오류의 message 그대로다(`ToolError`·`SdkMasterCliError`·`PublicCommandFailure` — 마지막은
/// 브로커·전송·응답 실패 전부 "Public command failed").
pub(crate) fn direct_run(tokens: Vec<String>, command_cwd: std::path::PathBuf, master: std::sync::Arc<gjc_tools::bash::MasterEnv>, agent_dir: PathBuf) -> Result<gjc_tools::bash::DirectSpawnOutput, String> {
    let args = parse_direct_args(&tokens)?;
    // 원본 `runSdkSpawn`의 인자·환경 검사: 여기의 capability·owner는 마스터 문맥이 보장한다.
    let Some(cwd) = args.cwd.map(|c| resolve_against(&command_cwd, &c)).filter(|c| !c.is_empty()) else {
        return Err("sdk spawn requires --cwd <dir>.".into());
    };
    let Some(prompt) = args.prompt.filter(|p| !p.is_empty()) else {
        return Err("sdk spawn requires --prompt <task>.".into());
    };
    let Some(attestation_epoch) = index_attestation_epoch(&agent_dir, &master.owner_session_id) else {
        return Err("No master role attestation exists for this session; relaunch with gjc --master.".into());
    };
    let idempotency_key = args.idempotency_key.filter(|k| !k.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let public_failed = "Public command failed".to_string();
    let mut options = EnsureOptions::new(&agent_dir);
    if gjc_broker::guard_operational_dir(&agent_dir).is_ok()
        && let Ok(exe) = std::env::current_exe()
    {
        options = options.launcher(gjc_sdk::broker::BrokerLauncher::gjc(exe));
    }
    let discovery = gjc_sdk::broker::ensure_broker(&options).map_err(|_| public_failed.clone())?;
    let mut input = json!({
        "task": prompt,
        "masterCapability": master.capability,
        "ownerSessionId": master.owner_session_id,
        "attestationEpoch": attestation_epoch,
        "cwd": cwd,
    });
    if let Some(obj) = input.as_object_mut() {
        if let Some(model) = &args.model {
            obj.insert("modelId".into(), json!(model));
        }
        if let Some(profile) = &args.profile {
            obj.insert("modelPreset".into(), json!(profile));
        }
    }
    let mut broker = BrokerClient::connect(&discovery, Duration::from_secs(10)).map_err(|_| public_failed.clone())?;
    let response = broker.request_frame("session.spawn", input, Some(&idempotency_key), SPAWN_TIMEOUT);
    broker.close();
    let response = response.map_err(|_| public_failed.clone())?;
    let rendered = if response.get("ok") == Some(&Value::Bool(true)) && let Some(result) = response.get("result").and_then(Value::as_object) {
        spawn_rendered(result)
    } else {
        return Err(public_failed);
    };
    let output = if args.json { rendered.to_string() } else { render_table(&rendered) };
    Ok(gjc_tools::bash::DirectSpawnOutput { output, exit_code: 0 })
}
/// 원본 `path.resolve(cwd)`(상대면 지금 작업 폴더에 붙인다).
fn git_resolve(cwd: &str) -> String {
    let path = std::path::Path::new(cwd);
    let resolved = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path) };
    resolved.to_string_lossy().into_owned()
}

/// `sdk spawn …`이면 실행해 종료 코드를 돌려준다(도움말 요청은 바깥 경로에 맡긴다).
pub fn run(rest: &[String]) -> Option<u8> {
    let op = match crate::sdk_scan::scan_spawn(rest) {
        Scan::Help => return None,
        Scan::Usage { command, json } => {
            let rendered = sdk_failure::render(&usage(), &command.iter().map(|s| s.to_string()).collect::<Vec<_>>(), json, None);
            return Some(emit(rendered));
        }
        Scan::Operation(op) => op,
    };
    match execute(&op) {
        Ok((_, text)) => {
            println!("{text}");
            Some(0)
        }
        Err(failure) => {
            let rendered = sdk_failure::render(&failure, &op.command.iter().map(|s| s.to_string()).collect::<Vec<_>>(), op.json, op.str("agent-dir"));
            Some(emit(rendered))
        }
    }
}

fn emit(rendered: Rendered) -> u8 {
    use std::io::Write;
    if !rendered.stdout.is_empty() {
        let _ = std::io::stdout().write_all(rendered.stdout.as_bytes());
    }
    if !rendered.stderr.is_empty() {
        let _ = std::io::stderr().write_all(rendered.stderr.as_bytes());
    }
    rendered.exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_sdk_state::index::IndexedSession;
    use std::path::Path;

    fn role(session_id: &str, pid: f64, inc: &str, epoch: &str) -> Value {
        json!({"version": 2, "ownerSessionId": session_id, "launchPid": pid, "launchProcessIncarnation": inc, "role": "master", "attestationEpoch": epoch})
    }

    fn row(session_id: &str, generation: f64, seq: f64, pid: f64, inc: &str, master_role: Option<Value>) -> IndexedSession {
        IndexedSession {
            session_id: session_id.into(),
            ephemeral: false,
            locator: json!({"version": 2, "stateRoot": "/root", "cwd": "/root", "worktreeRoot": "/root"}),
            endpoint_generation: generation,
            pid,
            process_incarnation: Some(json!(inc)),
            endpoint_mtime_ms: None,
            endpoint_file_id: None,
            live: true,
            index_seq: seq,
            lifecycle_request_id: None,
            abort_capability: None,
            close_capability: None,
            host_unregistered_reason: None,
            terminal_uncertain: false,
            forced_stale_release: false,
            host_incarnation: Some(json!(inc)),
            identity_provenance: "composite",
            activity: None,
            last_heartbeat_at: None,
            master_role,
            ambiguous: false,
            terminal: false,
        }
    }

    #[test]
    fn 증명_에폭은_같은_프로세스의_세대0_직접행이_채택한_가장_새_행에서_온다() {
        // launchPid가 정수 JSON이어도 pid(f64)와 수치 비교해 맞는다(원본 `attestation.launchPid === row.pid`).
        let pid = std::process::id() as f64;
        let inc = "linux:123";
        let direct = row("s1", 0.0, 1.0, pid, inc, Some(role("s1", pid, inc, "E1")));
        let effective = row("s1", 7.0, 2.0, pid, inc, Some(role("s1", pid, inc, "E1")));
        assert_eq!(newest_attestation_epoch(&[direct.clone(), effective.clone()], "s1").as_deref(), Some("E1"));
        // 소유자가 다르면 채택하지 않는다.
        assert!(newest_attestation_epoch(&[direct.clone(), effective.clone()], "other").is_none());
        // 직접 행이 증명과 다르면 유효 등록도 버린다.
        let mut forged = effective.clone();
        forged.master_role = Some(role("s1", pid, inc, "E2"));
        assert!(newest_attestation_epoch(&[direct, forged], "s1").is_none());
    }

    #[test]
    fn parse_direct_args는_원본_오류_문구를_그대로_던진다() {
        let args = parse_direct_args(&["gjc".into(), "sdk".into(), "spawn".into(), "--cwd".into(), "/x".into(), "--prompt".into(), "p".into(), "--idempotency-key".into(), "k".into(), "--json".into()]).unwrap();
        assert!(args.json && args.cwd.as_deref() == Some("/x") && args.prompt.as_deref() == Some("p") && args.idempotency_key.as_deref() == Some("k"));
        // `--cwd=/x` 형태도 받고 값이 비거나 다음 토큰이 없으면 requires a value다.
        let args = parse_direct_args(&["gjc".into(), "sdk".into(), "spawn".into(), "--cwd=/x".into()]).unwrap();
        assert_eq!(args.cwd.as_deref(), Some("/x"));
        for (tokens, want) in [
            (vec!["gjc", "sdk", "spawn", "--cwd"], "Master spawn flag --cwd requires a value."),
            (vec!["gjc", "sdk", "spawn", "--agent-dir", "/x"], "Master spawn cannot override the session agent directory."),
            (vec!["gjc", "sdk", "spawn", "--bogus", "1"], "Unsupported master spawn flag: --bogus"),
        ] {
            match parse_direct_args(&tokens.iter().map(|s| s.to_string()).collect::<Vec<_>>()) {
                Err(e) => assert_eq!(e, want),
                Ok(_) => panic!("{tokens:?}는 실패해야 합니다"),
            }
        }
        // 다음 토큰이 다른 플래그여도 값으로 삼는다(원본 `tokens[++index]`).
        let args = parse_direct_args(&["gjc".into(), "sdk".into(), "spawn".into(), "--cwd".into(), "--prompt".into()]).unwrap();
        assert_eq!(args.cwd.as_deref(), Some("--prompt"));
    }

    #[test]
    fn resolve_against는_상대_cwd를_명령_작업폴더에_붙여_접는다() {
        assert_eq!(resolve_against(Path::new("/a/b"), "c"), "/a/b/c");
        assert_eq!(resolve_against(Path::new("/a/b"), "../c"), "/a/c");
        assert_eq!(resolve_against(Path::new("/a/b"), "/x/y"), "/x/y");
        assert_eq!(resolve_against(Path::new("/a/b"), "./c"), "/a/b/c");
    }

    #[test]
    fn newest_attestation_epoch_ignores_non_safe_integer_index_seq() {
        let pid = std::process::id() as f64;
        let inc = "linux:123";
        let direct = row("s1", 0.0, 1.0, pid, inc, Some(role("s1", pid, inc, "E1")));
        let valid_eff = row("s1", 2.0, 5.0, pid, inc, Some(role("s1", pid, inc, "E1")));
        let bad_seq = row("s1", 3.0, f64::NAN, pid, inc, Some(role("s1", pid, inc, "E1")));
        let frac_seq = row("s1", 4.0, 9.5, pid, inc, Some(role("s1", pid, inc, "E1")));
        assert_eq!(
            newest_attestation_epoch(&[direct, valid_eff, bad_seq, frac_seq], "s1").as_deref(),
            Some("E1")
        );
    }
}

//! spawn 자식 기판. 원본 `sdk/broker/spawn-substrate.ts`의 headless 제공자(`launchHeadlessSubstrate`·`verify`·`resolveLifecycleOwner`·`close`).
//!
//! 기판은 자식 호스트 프로세스를 셸 없이 직접 띄우고(`argv`·환경은 호출자가 정한다), 그 프로세스를 정확히 가리키는 증명(`pid` + 프로세스 incarnation +
//! 증명 상태 파일)을 돌려준다. 이후 `verify`·`close`는 증명이 가리키는 바로 그 프로세스에만 작용한다(pid만으로 신호를 보내지 않는다).
//!
//! tmux/psmux 관리형 기판은 `spawn_tmux.rs`가 담당한다: tmux 바이너리가 있으면(네이티브·psmux 아님) 원본처럼 tmux를 고르고,
//! 없으면 headless로 둔다. 관리형 증명 실패는 검증된 정리 뒤에만 headless로 넘어간다(`planned_spawn_failed` 계획 실패뿐).
//! 원본의 headless는 `Bun.spawn`으로 stdio를 모두 버린다 — 여기서도 같다(자식 진단은 자식의 `lifecycle.failure` 파일이 맡는다).

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gjc_sdk_state::process::process_incarnation;
use serde_json::{Value, json};

const CLOSE_GRACE: Duration = Duration::from_millis(2_000);
const CLOSE_POLL: Duration = Duration::from_millis(50);
const MAX_ENV_VALUE: usize = 4096;

pub(crate) struct LaunchSpec {
    pub child_session_id: String,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub inherited_env: Vec<(String, String)>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Verdict {
    Verified,
    Mismatch,
    Gone,
}

pub(crate) enum Launched {
    Proof(Value),
    Failed { code: &'static str, message: String },
}

fn failure_message(code: &str) -> &'static str {
    if code == "substrate_unavailable" { "No safe spawn substrate is available." } else { "The selected spawn substrate could not be proven exactly." }
}

fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn env_value_ok(value: &str) -> bool {
    value.encode_utf16().count() <= MAX_ENV_VALUE && !value.contains('\0')
}

/// 원본 `validLaunchSpec`.
fn valid_spec(spec: &LaunchSpec) -> bool {
    let text_ok = |s: &str| !s.is_empty() && s.encode_utf16().count() <= MAX_ENV_VALUE && !s.contains('\0');
    text_ok(&spec.child_session_id) && spec.cwd.is_absolute() && text_ok(&spec.cwd.to_string_lossy()) && !spec.argv.is_empty() && spec.argv.iter().all(|a| text_ok(a)) && spec.env.iter().all(|(k, v)| env_name_ok(k) && env_value_ok(v))
}

/// `encodeURIComponent(value).replaceAll(".", "%2E")`.
fn encode_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 원본 `stateFileFor`: `<cwd>/.gjc/_session-<id>/runtime/spawn-substrates/<providerIdentity>.json`.
fn state_file_for(cwd: &Path, child_id: &str, provider_identity: &str) -> PathBuf {
    cwd.join(".gjc").join(format!("_session-{}", encode_segment(child_id))).join("runtime").join("spawn-substrates").join(format!("{provider_identity}.json"))
}

fn write_state(file: &Path, state: &Value) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = file.parent().ok_or_else(|| std::io::Error::other("no parent"))?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut handle = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    handle.write_all(format!("{state}\n").as_bytes())?;
    handle.sync_all()?;
    std::fs::File::open(dir)?.sync_all()
}

fn signal_exact(pid: u32, incarnation: &str, signal: i32) -> bool {
    if process_incarnation(f64::from(pid)).as_deref() != Some(incarnation) {
        return false;
    }
    // SAFETY: 증명한 incarnation의 프로세스다. 프로세스 그룹을 이끄는 자식이라 그룹 전체에 보낸다.
    unsafe {
        libc::kill(-(pid as i32), signal);
        libc::kill(pid as i32, signal) == 0
    }
}

/// 자식 호스트를 띄우고 증명을 만든다(원본 `launch`). 다중화 선택이 tmux면 관리형 기판, 아니면 headless다.
pub(crate) fn launch(spec: &LaunchSpec) -> Launched {
    let failed = |code: &'static str| Launched::Failed { code, message: failure_message(code).to_string() };
    if !valid_spec(spec) {
        return failed("substrate_proof_failed");
    }
    // 원본 `filterInheritedEnvironment` + `launchEnv = { ...inherited.environment, ...spec.env }`.
    let mut inherited: Vec<(String, String)> = spec.inherited_env.iter().filter(|(k, v)| env_name_ok(k) && env_value_ok(v)).cloned().collect();
    inherited.sort_by(|a, b| gjc_session::locale_compare(&a.0, &b.0));
    let mut launch_env = inherited.clone();
    launch_env.extend(spec.env.iter().cloned());
    match crate::spawn_tmux::select(&launch_env) {
        crate::spawn_tmux::Selection::ProofFailed => failed("substrate_proof_failed"),
        crate::spawn_tmux::Selection::Tmux => launch_tmux(spec, &inherited, &launch_env),
        crate::spawn_tmux::Selection::None => launch_headless(spec, &inherited),
    }
}

/// 원본 `boundedDetail`: 오류 메시지의 처음 4096자(길면 `…`)를 `": …"`로 붙인다.
fn bounded_detail(message: &str) -> String {
    let text: String = message.chars().take(4097).collect();
    if text.chars().count() > 4096 {
        format!(": {}…", text.chars().take(4096).collect::<String>())
    } else {
        format!(": {text}")
    }
}

/// 원본의 tmux 발사 갈래: 관리형 기판이면서 실패 규칙(headless 폴백은 계획된 spawn 실패·검증된 정리뿐)을 따른다.
fn launch_tmux(spec: &LaunchSpec, inherited: &[(String, String)], launch_env: &[(String, String)]) -> Launched {
    let launch = crate::spawn_tmux::Launch { child_session_id: &spec.child_session_id, cwd: spec.cwd.to_string_lossy().into_owned(), argv: &spec.argv, env: &spec.env };
    let managed = match crate::spawn_tmux::launch_managed(launch_env, &launch) {
        Ok(managed) => managed,
        Err(error) => {
            // 원본 `launchFailureMessage`(`tmux substrate launch failed` + boundedDetail).
            let failure = format!("tmux substrate launch failed{}", bounded_detail(&error.message));
            // 원본 `cleanupWasVerifiedAfterManagedLaunchFailure`: 계획된 spawn 실패이고 정리가 불확실하지 않을 때만 headless로 넘어간다.
            let cleanup_verified = !error.aggregate && error.message.contains("planned_spawn_failed") && !error.message.contains("cleanup_uncertain");
            if !cleanup_verified {
                let tail = if error.aggregate { format!("tmux substrate cleanup failed{}", bounded_detail(&error.message)) } else { "tmux substrate cleanup could not be verified".to_string() };
                return Launched::Failed { code: "substrate_proof_failed", message: format!("{failure}; {tail}") };
            }
            return match launch_headless(spec, inherited) {
                failed @ Launched::Failed { code: _, message: _ } => {
                    let Launched::Failed { code, message } = failed else { unreachable!() };
                    Launched::Failed { code, message: format!("{failure}; headless substrate failed: {message}") }
                }
                ok => ok,
            };
        }
    };
    let incarnation = process_incarnation(managed.pid as f64);
    let verified = crate::spawn_tmux::verify_managed(&managed, launch_env);
    if incarnation.is_none() || verified != Verdict::Verified {
        // 원본: 증명 실패 — 정리를 시도하고, 정리 성공이면 headless로, 정리 실패면 `substrate_proof_failed`.
        let failure = "tmux substrate launch failed: exact substrate proof failed".to_string();
        // 원본 `provider.closeManaged(managed, env)`: 발사 환경이 아니라 공급자(브로커 프로세스) 환경으로 정리한다.
        if let Err(cleanup) = crate::spawn_tmux::close_managed(&managed, &gjc_session::tmux::full_env()) {
            return Launched::Failed { code: "substrate_proof_failed", message: format!("{failure}; tmux substrate cleanup failed{}", bounded_detail(&cleanup)) };
        }
        return match launch_headless(spec, inherited) {
            failed @ Launched::Failed { .. } => {
                let Launched::Failed { code, message } = failed else { unreachable!() };
                Launched::Failed { code, message: format!("{failure}; headless substrate failed: {message}") }
            }
            ok => ok,
        };
    }
    let incarnation = incarnation.unwrap_or_default();
    Launched::Proof(json!({
        "substrateKind": "tmux",
        "providerIdentity": managed.provider_identity,
        "nativeSessionId": managed.native_session_id,
        "pid": managed.pid,
        "processIncarnation": incarnation,
        // 원본 `managedStateProof`.
        "stateFileProof": {
            "sessionName": managed.name,
            "sessionId": managed.session_id,
            "sessionStateFile": managed.session_state_file,
            "ownerGeneration": managed.owner_generation,
            "serverPid": managed.server_pid,
            "serverStartTime": managed.server_start_time,
        },
    }))
}

/// 자식 호스트를 띄우고 증명을 만든다(원본 `launchHeadlessSubstrate`). 실패하면 띄운 프로세스는 끝낸다.
fn launch_headless(spec: &LaunchSpec, inherited: &[(String, String)]) -> Launched {
    let failed = |code: &'static str| Launched::Failed { code, message: failure_message(code).to_string() };
    let mut command = Command::new(&spec.argv[0]);
    command.args(&spec.argv[1..]).current_dir(&spec.cwd).env_clear();
    for (name, value) in inherited {
        command.env(name, value);
    }
    for (name, value) in &spec.env {
        command.env(name, value);
    }
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let Ok(mut child) = command.spawn() else { return failed("substrate_unavailable") };
    let pid = child.id();
    // 끝난 자식은 좀비로 남아 incarnation이 계속 읽힌다. 거둬서 "사라짐" 증명이 가능하게 한다.
    let Some(incarnation) = process_incarnation(f64::from(pid)) else {
        // SAFETY: 방금 우리가 띄운 자식이다.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
        return failed("substrate_proof_failed");
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let provider_identity = crate::ops_lifecycle::uuid_v4();
    let state = json!({"version": 1, "pid": pid, "processIncarnation": incarnation, "providerIdentity": provider_identity, "childSessionId": spec.child_session_id, "createdAt": crate::now_ms()});
    let state_file = state_file_for(&spec.cwd, &spec.child_session_id, &provider_identity);
    if write_state(&state_file, &state).is_err() {
        signal_exact(pid, &incarnation, libc::SIGKILL);
        return failed("substrate_proof_failed");
    }
    Launched::Proof(json!({
        "substrateKind": "headless",
        "providerIdentity": provider_identity,
        "pid": pid,
        "processIncarnation": incarnation,
        "stateFileProof": {"stateFile": state_file.to_string_lossy(), "childSessionId": spec.child_session_id},
    }))
}

fn read_state(file: &str) -> Option<Value> {
    let state: Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    let map = state.as_object()?;
    let ok = map.keys().all(|k| matches!(k.as_str(), "version" | "pid" | "processIncarnation" | "providerIdentity" | "childSessionId" | "createdAt"))
        && map.get("version") == Some(&json!(1))
        && map.get("pid").and_then(Value::as_u64).is_some_and(|p| p > 0)
        && ["processIncarnation", "providerIdentity", "childSessionId"].iter().all(|k| map.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
        && map.get("createdAt").and_then(Value::as_u64).is_some();
    ok.then_some(state)
}

/// 원본 `managedProofFrom`의 조기 반환 조건 그대로: 증명 JSON에서 관리형 입력을 다시 만든다.
pub(crate) fn managed_proof_from(proof: &Value) -> Option<gjc_session::tmux::session_create::ManagedProof> {
    let kind = proof.get("substrateKind").and_then(Value::as_str);
    let state = proof.get("stateFileProof").and_then(Value::as_object)?;
    let nonempty = |k: &str| state.get(k).and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty());
    let (name, session_id, session_state_file, owner_generation, server_pid, server_start_time) =
        (nonempty("sessionName")?, nonempty("sessionId")?, nonempty("sessionStateFile")?, nonempty("ownerGeneration")?, state.get("serverPid").and_then(Value::as_u64).filter(|p| *p > 0)?, nonempty("serverStartTime")?);
    let native_session_id = proof.get("nativeSessionId").and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty())?;
    let pid = proof.get("pid").and_then(Value::as_u64).filter(|p| *p > 0)?;
    let provider_identity = proof.get("providerIdentity").and_then(Value::as_str).unwrap_or_default().to_string();
    let psmux_incarnation = match kind {
        Some("tmux") => {
            if state.get("psmuxIncarnation").is_some() {
                return None;
            }
            None
        }
        Some("psmux") => Some(nonempty("psmuxIncarnation")?),
        _ => return None,
    };
    Some(gjc_session::tmux::session_create::ManagedProof { name, native_session_id, server_pid: server_pid as i64, server_start_time, owner_generation, session_id, session_state_file, pid: pid as i64, provider_identity, psmux_incarnation })
}

/// 원본 `verify`: 기판별로 증명을 재확인한다.
pub(crate) fn verify(proof: &Value) -> Verdict {
    match proof.get("substrateKind").and_then(Value::as_str) {
        Some("headless") => verify_headless(proof),
        Some("tmux") | Some("psmux") => verify_tmux(proof),
        _ => Verdict::Mismatch,
    }
}

/// 원본 `verify`의 tmux/psmux 몫: 다중화 재증명(`verifyManagedGjcTmuxSession`) + pid incarnation 대조.
fn verify_tmux(proof: &Value) -> Verdict {
    let Some(managed) = managed_proof_from(proof) else { return Verdict::Mismatch };
    let env = gjc_session::tmux::full_env();
    let verdict = crate::spawn_tmux::verify_managed(&managed, &env);
    if verdict != Verdict::Verified {
        return verdict;
    }
    let (Some(pid), Some(incarnation)) = (proof.get("pid").and_then(Value::as_u64), proof.get("processIncarnation").and_then(Value::as_str)) else {
        return Verdict::Mismatch;
    };
    match process_incarnation(pid as f64) {
        Some(now) if now == incarnation => Verdict::Verified,
        Some(_) => Verdict::Mismatch,
        None => {
            // 원본 `isGone`: 신호 0으로 정말 없어졌는지 확인한다(EPERM도 살아 있는 것으로 본다).
            // SAFETY: 신호 0은 존재 확인만 한다.
            let r = unsafe { libc::kill(pid as i32, 0) };
            let gone = r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if gone { Verdict::Gone } else { Verdict::Mismatch }
        }
    }
}

/// 원본 `verify`(headless 몫): 증명 상태 파일이 증명과 일치하고 그 pid의 incarnation이 같으면 verified.
fn verify_headless(proof: &Value) -> Verdict {
    if proof.get("substrateKind").and_then(Value::as_str) != Some("headless") {
        return Verdict::Mismatch;
    }
    let state_proof = proof.get("stateFileProof");
    let (Some(state_file), Some(child_id)) = (state_proof.and_then(|s| s.get("stateFile")).and_then(Value::as_str), state_proof.and_then(|s| s.get("childSessionId")).and_then(Value::as_str)) else {
        return Verdict::Mismatch;
    };
    let Some(state) = read_state(state_file) else { return Verdict::Mismatch };
    let (Some(pid), Some(incarnation)) = (proof.get("pid").and_then(Value::as_u64).filter(|p| *p > 0), proof.get("processIncarnation").and_then(Value::as_str).filter(|s| !s.is_empty())) else {
        return Verdict::Mismatch;
    };
    if state.get("pid").and_then(Value::as_u64) != Some(pid) || state.get("processIncarnation").and_then(Value::as_str) != Some(incarnation) || state.get("providerIdentity") != proof.get("providerIdentity") || state.get("childSessionId").and_then(Value::as_str) != Some(child_id) {
        return Verdict::Mismatch;
    }
    match process_incarnation(pid as f64) {
        Some(now) if now == incarnation => Verdict::Verified,
        Some(_) => Verdict::Mismatch,
        None => {
            // 읽을 수 없으면 정말 없어졌는지 신호 0으로 확인한다(원본 `isGone`).
            // SAFETY: 신호 0은 존재 확인만 한다.
            let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
            if alive { Verdict::Mismatch } else { Verdict::Gone }
        }
    }
}

/// 소유자 해석 실패 이유(원본 `SpawnLifecycleOwnerResolution`).
pub(crate) enum OwnerError {
    Deadline,
    Unsupported,
    ProofFailed,
    Ambiguous,
}

impl OwnerError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            OwnerError::Deadline => "owner_deadline",
            OwnerError::Unsupported => "owner_unsupported",
            OwnerError::ProofFailed => "owner_proof_failed",
            OwnerError::Ambiguous => "owner_ambiguous",
        }
    }
}

/// 원본 `resolveLifecycleOwner`: headless는 기판 프로세스가 곧 소유자, tmux는 감독자 pane의 유일한 직계 자식이 소유자다.
pub(crate) fn resolve_owner(proof: &Value, deadline_at: i64) -> Result<(u32, String), OwnerError> {
    let expired = || i64::try_from(crate::now_ms()).unwrap_or(i64::MAX) >= deadline_at;
    if expired() {
        return Err(OwnerError::Deadline);
    }
    let kind = proof.get("substrateKind").and_then(Value::as_str);
    if kind != Some("headless") && kind != Some("tmux") {
        return Err(OwnerError::Unsupported);
    }
    let (Some(pid), Some(incarnation)) = (proof.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()), proof.get("processIncarnation").and_then(Value::as_str).filter(|s| !s.is_empty())) else {
        return Err(OwnerError::ProofFailed);
    };
    if verify(proof) != Verdict::Verified {
        return Err(OwnerError::ProofFailed);
    }
    if kind == Some("tmux") {
        let Some(managed) = managed_proof_from(proof) else { return Err(OwnerError::ProofFailed) };
        return crate::spawn_tmux::resolve_owner_managed(&managed, incarnation, deadline_at, || i64::try_from(crate::now_ms()).unwrap_or(i64::MAX), || verify(proof));
    }
    if expired() {
        return Err(OwnerError::Deadline);
    }
    if verify(proof) != Verdict::Verified || process_incarnation(f64::from(pid)).as_deref() != Some(incarnation) {
        return Err(OwnerError::ProofFailed);
    }
    if expired() { Err(OwnerError::Deadline) } else { Ok((pid, incarnation.to_string())) }
}

fn wait_for_exit(proof: &Value) -> Verdict {
    let until = Instant::now() + CLOSE_GRACE;
    loop {
        let verdict = verify(proof);
        if verdict != Verdict::Verified || Instant::now() >= until {
            return verdict;
        }
        std::thread::sleep(CLOSE_POLL);
    }
}

/// 원본 `close`: 기판별로 증명된 프로세스만 닫는다. tmux는 관리형 세션의 정확한 소유자를 닫고(headless는 SIGTERM → 2초 안에 사라지지 않으면 SIGKILL),
/// 실패는 원본의 `code`(예: `substrate_close_pending`)로 돌려준다.
pub(crate) fn close(proof: &Value) -> Result<(), String> {
    let kind = proof.get("substrateKind").and_then(Value::as_str);
    if kind == Some("tmux") || kind == Some("psmux") {
        let verdict = verify(proof);
        if verdict != Verdict::Verified {
            return Err(format!("substrate_{}", verdict_name(verdict)));
        }
        let Some(managed) = managed_proof_from(proof) else { return Err("substrate_close_failed".into()) };
        let env = gjc_session::tmux::full_env();
        return crate::spawn_tmux::close_managed(&managed, &env).map_err(|_| "substrate_close_failed".to_string());
    }
    if kind != Some("headless") {
        return Err("substrate_mismatch".into());
    }
    let verdict = verify(proof);
    if verdict != Verdict::Verified {
        return Err(format!("substrate_{}", verdict_name(verdict)));
    }
    let (Some(pid), Some(incarnation)) = (proof.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()), proof.get("processIncarnation").and_then(Value::as_str)) else {
        return Err("substrate_mismatch".into());
    };
    let failure = |verdict: Verdict| if verdict == Verdict::Verified { "substrate_close_pending".to_string() } else { format!("substrate_{}", verdict_name(verdict)) };
    let after = |proof: &Value| {
        let verdict = verify(proof);
        // 읽을 수 있던 incarnation이 사라졌고 프로세스도 없으면 사라진 것이다.
        if verdict == Verdict::Mismatch && process_incarnation(f64::from(pid)).is_none() && unsafe { libc::kill(pid as i32, 0) } != 0 { Verdict::Gone } else { verdict }
    };
    if !signal_exact(pid, incarnation, libc::SIGTERM) {
        let verdict = after(proof);
        return if verdict == Verdict::Gone { Ok(()) } else { Err(failure(verdict)) };
    }
    let verdict = match wait_for_exit(proof) {
        Verdict::Mismatch => after(proof),
        other => other,
    };
    if verdict == Verdict::Gone {
        return Ok(());
    }
    if verdict != Verdict::Verified {
        return Err(failure(verdict));
    }
    if !signal_exact(pid, incarnation, libc::SIGKILL) {
        let verdict = after(proof);
        return if verdict == Verdict::Gone { Ok(()) } else { Err(failure(verdict)) };
    }
    let verdict = match wait_for_exit(proof) {
        Verdict::Mismatch => after(proof),
        other => other,
    };
    if verdict == Verdict::Gone { Ok(()) } else { Err(failure(verdict)) }
}

fn verdict_name(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Verified => "verified",
        Verdict::Mismatch => "mismatch",
        Verdict::Gone => "gone",
    }
}

//! spawn 관리형 tmux 기판. 원본 `sdk/broker/spawn-substrate.ts`의 관리형 몫: `defaultMultiplexerSelection`(POSIX),
//! `launchManaged` 뒤의 incarnation·verify 대조, `verifyManagedGjcTmuxSession`, `forceCloseManagedGjcTmuxSession`,
//! `resolveLifecycleOwner`의 tmux 갈래.
//!
//! 실제 세션 만들기는 `gjc_session::tmux::session_create::create_managed`(`createManagedGjcTmuxSession`,
//! `createGjcTmuxSession`의 `launch` 경로)에 있다.
//!
//! 이식하지 않은 범위: Windows psmux(권한 기록·`-L` 네임스페이스·`ProviderAuthority`), macOS 경로(협동 종료·말록 정리·감독자 argv의 둘째 칸),
//! 프로젝트 `.env` 신뢰 스냅샷(이 구현은 `.env`를 환경으로 읽지 않는다), psmux 탐지 캐시(같은 프로세스 안에서 결과가 같다), 서비스 cgroup 스코프
//! 부트스트랩(`--internal-tmux-owner-isolation` 미이식 — 그 계획은 실패로 돌아간다).

use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use gjc_sdk_state::process::process_incarnation;
use gjc_session::tmux::{self as t, session_create};

use crate::spawn_substrate::{OwnerError, Verdict};

/// 원본 `SpawnMultiplexerSelection`.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Selection {
    None,
    Tmux,
    ProofFailed,
}

fn env_get<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn env_trimmed<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env_get(env, name).map(str::trim).filter(|v| !v.is_empty())
}

fn env_disabled(env: &[(String, String)], name: &str) -> bool {
    matches!(env_get(env, name).map(|v| v.trim().to_lowercase()).as_deref(), Some("0" | "false" | "off" | "no"))
}

/// 원본 `Bun.which`: 경로 구분자가 있으면 그 실행 파일, 없으면 `PATH`에서 첫 실행 가능 파일의 절대 경로.
fn which(command: &str, env: &[(String, String)]) -> Option<String> {
    let candidate = command.trim().trim_matches(|c| c == '"' || c == '\'');
    if candidate.is_empty() {
        return None;
    }
    let executable = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        })
    };
    if candidate.contains('/') {
        let p = Path::new(candidate);
        return executable(p).then(|| candidate.to_string());
    }
    for dir in env_get(env, "PATH").unwrap_or_default().split(':') {
        let dir = if dir.is_empty() { "." } else { dir };
        let p = Path::new(dir).join(candidate);
        if executable(&p) {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

/// 원본 `probeVersionOutput`: `-V`, `--version`을 차례로 돌려 처음으로 0이며 비어 있지 않은 출력.
fn probe_version(command: &str, env: &[(String, String)]) -> String {
    for flag in ["-V", "--version"] {
        let Ok(out) = Command::new(command).arg(flag).env_clear().envs(env.iter().map(|(k, v)| (k, v))).output() else { continue };
        let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).to_lowercase();
        if out.status.success() && !text.trim().is_empty() {
            return text;
        }
    }
    String::new()
}

/// 원본 `detectPsmux`(POSIX 갈래): 명시된 psmux 명령이거나 버전 출력이 psmux 계열 표지를 담으면 참.
fn detect_psmux(command: &str, env: &[(String, String)]) -> bool {
    if let Some(explicit) = env_trimmed(env, "GJC_PSMUX_COMMAND") {
        let n = explicit.to_lowercase();
        if n == "psmux" || n == "pmux" || n.ends_with("/psmux") || n.ends_with("/pmux") || n.ends_with("\\psmux") || n.ends_with("\\pmux") {
            return true;
        }
        if let (Some(a), Some(b)) = (which(explicit, env), which(command, env))
            && a == b
        {
            return true;
        }
    }
    if env_disabled(env, "GJC_PSMUX_DETECTION") {
        return false;
    }
    let Some(resolved) = which(command, env) else { return false };
    let output = probe_version(&resolved, env);
    ["psmux", "pmux"].iter().any(|m| output.contains(m))
}

/// 원본 `ResolvedTmuxBinary`.
pub(crate) struct TmuxBinary {
    pub command: String,
    pub is_psmux: bool,
}

/// 원본 `resolveGjcTmuxBinary`(POSIX): `GJC_TMUX_COMMAND` 운영자 지정이 우선, 없으면 `tmux`.
/// (프로젝트 `.env` 신뢰 스냅샷은 이 구현에 없다 — 운영자 환경의 값을 그대로 신뢰한다.)
fn resolve_binary(env: &[(String, String)]) -> TmuxBinary {
    if let Some(explicit) = env_trimmed(env, "GJC_TMUX_COMMAND") {
        return TmuxBinary { command: explicit.to_string(), is_psmux: detect_psmux(explicit, env) };
    }
    TmuxBinary { command: "tmux".to_string(), is_psmux: which("tmux", env).is_some() && detect_psmux("tmux", env) }
}

/// 원본 `rejectUnsafeToken`.
fn safe_token(value: &str) -> Result<String, ()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace() || b == 0) || trimmed.chars().any(|c| ";&|`$<>".contains(c)) {
        return Err(());
    }
    Ok(trimmed.to_string())
}

/// 원본 `defaultMultiplexerSelection`의 POSIX 갈래.
pub(crate) fn select(env: &[(String, String)]) -> Selection {
    let binary = resolve_binary(env);
    if which(&binary.command, env).is_none() {
        return Selection::None;
    }
    if binary.is_psmux {
        return Selection::ProofFailed;
    }
    // `resolveGjcTmuxProviderContext`: psmux는 POSIX에서 모호 오류, 토큰이 안전하면 native-tmux.
    match safe_token(&binary.command) {
        Ok(_) => Selection::Tmux,
        Err(()) => Selection::ProofFailed,
    }
}

/// 원본 `ManagedTmuxLaunchSpec`.
pub(crate) struct Launch<'a> {
    pub child_session_id: &'a str,
    pub cwd: String,
    pub argv: &'a [String],
    pub env: &'a [(String, String)],
}

/// 원본 `launchManaged`(동기 호출) + provider의 incarnation·verify 대조까지.
pub(crate) fn launch_managed(env: &[(String, String)], spec: &Launch) -> Result<session_create::ManagedProof, session_create::ManagedLaunchError> {
    let spec = session_create::ManagedSpec { child_session_id: spec.child_session_id, cwd: spec.cwd.as_str(), argv: spec.argv, env: spec.env };
    session_create::create_managed(env, &spec)
}

fn is_gone_error(message: &str) -> bool {
    message.starts_with("gjc_tmux_session_not_found:") || message.contains("no server running") || message.contains("failed to connect to server") || message.contains("error connecting to")
}

/// 원본 `providerIdentity`: `JSON.stringify([kind, command, namespace, executableIdentity])`.
pub(crate) fn provider_identity(env: &[(String, String)]) -> String {
    serde_json::to_string(&serde_json::json!(["native-tmux", t::tmux_command_env(env), serde_json::Value::Null, serde_json::Value::Null])).unwrap_or_default()
}

/// 원본 `verifyManagedGjcTmuxSession`(네이티브 tmux): 모든 가변 다중화 식별 필드를 재증명한다.
pub(crate) fn verify_managed(expected: &session_create::ManagedProof, env: &[(String, String)]) -> Verdict {
    let verdict = (|| -> Result<(), String> {
        let session = t::status_session_env(&expected.name, env)?;
        let (native, server_pid, server_start) = t::prove_mutation_target_env(&expected.name, env)?;
        if session.name != expected.name
            || session.native_session_id.as_deref() != Some(expected.native_session_id.as_str())
            || session.session_id.as_deref() != Some(expected.session_id.as_str())
            || session.session_state_file.as_deref() != Some(expected.session_state_file.as_str())
            || session.owner_generation.as_deref() != Some(expected.owner_generation.as_str())
            || session.pane_pids.len() != 1
            || session.pane_pids[0] != expected.pid
            || native != expected.native_session_id
            || server_pid != expected.server_pid
            || server_start != expected.server_start_time
            || session.psmux_incarnation.is_some()
            || provider_identity(env) != expected.provider_identity
        {
            return Err("mismatch".into());
        }
        Ok(())
    })();
    match verdict {
        Ok(()) => Verdict::Verified,
        Err(m) if is_gone_error(&m) => Verdict::Gone,
        Err(_) => Verdict::Mismatch,
    }
}

/// 원본 `forceCloseManagedGjcTmuxSession`: 먼저 재증명하고, 통과하면 그 정확한 소유자만 닫는다.
pub(crate) fn close_managed(expected: &session_create::ManagedProof, env: &[(String, String)]) -> Result<(), String> {
    // psmux 영속 권한은 리눅스에 없다(`managedProofAuthority`가 `null`이 되는 경로).
    if expected.psmux_incarnation.is_some() {
        return Err(format!("gjc_tmux_owner_changed:{}", expected.name));
    }
    if verify_managed(expected, env) != Verdict::Verified {
        return Err(format!("gjc_tmux_owner_changed:{}", expected.name));
    }
    // 원본 `forceCloseGjcTmuxSession`(Linux 커널 신호 경로). deps.expectedManagedProof 재증명은 방금 위의 verify와 같은 판정이다.
    t::session_ops::force_close(&expected.name, Some(&expected.session_id), Some(&expected.session_state_file)).map(|_| ())
}

// ───────────────────────── 수명주기 소유자 해석 ─────────────────────────

/// 원본 `SpawnLifecycleProcess`(네이티브 `Process` 참조): pidfd로 묶은 한 화신.
struct Pinned {
    pid: u32,
    incarnation: String,
    fd: OwnedFd,
}

fn read_ppid(pid: u32) -> Option<u32> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    text.lines().find_map(|l| l.strip_prefix("PPid:")?.trim().parse().ok())
}

fn read_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..].split_whitespace().next()?.chars().next()
}

/// 원본 `Process.fromPid`: pidfd를 열고 시작 시각 화신이 같은 실행 중 프로세스만.
fn open_process(pid: u32) -> Option<Pinned> {
    let incarnation = process_incarnation(f64::from(pid))?;
    // SAFETY: pidfd_open은 pid와 플래그만 받는 시스템 호출이다.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if raw < 0 {
        return None;
    }
    // SAFETY: 방금 열린 새 파일 서술자의 소유권을 넘긴다.
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    let pinned = Pinned { pid, incarnation, fd };
    if pinned.status() != Status::Running || process_incarnation(f64::from(pid)).as_deref() != Some(pinned.incarnation.as_str()) {
        return None;
    }
    Some(pinned)
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Status {
    Running,
    Exited,
}

impl Pinned {
    /// 원본 `status()`: pidfd가 종료를 알리거나 상태가 Z면 Exited. 읽기 오류는 Running 쪽으로 둔다.
    fn status(&self) -> Status {
        let mut pfd = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: pollfd 하나짜리 배열에 대한 poll이다.
        let r = unsafe { libc::poll(&mut pfd, 1, 0) };
        if r < 0 {
            return Status::Running;
        }
        if r > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Status::Exited;
        }
        if read_state(self.pid) == Some('Z') {
            return Status::Exited;
        }
        Status::Running
    }

    fn ppid(&self) -> Option<u32> {
        (self.status() == Status::Running).then(|| read_ppid(self.pid)).flatten()
    }

    /// 원본 `children()`: `/proc/<pid>/task/<tid>/children`을 모아 정확한 직계 자식만.
    fn children(&self) -> Vec<Pinned> {
        if self.status() == Status::Exited {
            return Vec::new();
        }
        if process_incarnation(f64::from(self.pid)).as_deref() != Some(self.incarnation.as_str()) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{}/task", self.pid)) else { return out };
        for task in tasks.flatten() {
            let Some(tid) = task.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(content) = std::fs::read_to_string(format!("/proc/{}/task/{}/children", self.pid, tid)) else { continue };
            for part in content.split_whitespace() {
                let Ok(child_pid) = part.parse::<u32>() else { continue };
                if !seen.insert(child_pid) {
                    continue;
                }
                let Some(child) = open_process(child_pid) else { continue };
                if read_ppid(child.pid) == Some(self.pid) {
                    out.push(child);
                }
            }
        }
        out
    }
}

/// 원본 `live`(resolveLifecycleOwner 안쪽): 핀·신선한 참조·incarnation이 모두 같은 실행 중 프로세스만.
fn live(reference: &Pinned, pid: u32, incarnation: &str, ppid: Option<u32>) -> bool {
    if reference.pid != pid || reference.incarnation != incarnation || reference.status() != Status::Running {
        return false;
    }
    if let Some(p) = ppid
        && reference.ppid() != Some(p)
    {
        return false;
    }
    let Some(fresh) = open_process(pid) else { return false };
    fresh.pid == pid && fresh.incarnation == incarnation && fresh.status() == Status::Running && (ppid.is_none() || fresh.ppid() == ppid) && process_incarnation(f64::from(pid)).as_deref() == Some(incarnation)
}

/// 원본 `resolveLifecycleOwner`의 tmux 갈래: 부모(pane 감독자)가 살아 있는 동안 유일한 직계 자식을 기다린다.
pub(crate) fn resolve_owner_managed<F>(proof: &session_create::ManagedProof, parent_incarnation: &str, deadline_at: i64, now_ms: impl Fn() -> i64, mut verify: F) -> Result<(u32, String), crate::spawn_substrate::OwnerError>
where
    F: FnMut() -> Verdict,
{
    let expired = || now_ms() >= deadline_at;
    if expired() {
        return Err(OwnerError::Deadline);
    }
    if verify() != Verdict::Verified {
        return Err(OwnerError::ProofFailed);
    }
    if expired() {
        return Err(OwnerError::Deadline);
    }
    let parent_pid = proof.pid as u32;
    let Some(parent) = open_process(parent_pid) else { return Err(OwnerError::ProofFailed) };
    let parent_live = || live(&parent, parent_pid, parent_incarnation, None);
    if !parent_live() {
        return Err(OwnerError::ProofFailed);
    }
    loop {
        if expired() {
            return Err(OwnerError::Deadline);
        }
        if !parent_live() {
            return Err(OwnerError::ProofFailed);
        }
        let children = parent.children();
        if children.len() > 1 {
            return Err(OwnerError::Ambiguous);
        }
        if let Some(child) = children.into_iter().next() {
            let (pid, incarnation) = (child.pid, child.incarnation.clone());
            if pid == 0 || incarnation.is_empty() || pid == parent.pid {
                return Err(OwnerError::ProofFailed);
            }
            let child_live = || live(&child, pid, &incarnation, Some(parent_pid));
            if !child_live() || !parent_live() {
                return Err(OwnerError::ProofFailed);
            }
            if verify() != Verdict::Verified {
                if expired() {
                    return Err(OwnerError::Deadline);
                }
                return Err(OwnerError::ProofFailed);
            }
            if expired() {
                return Err(OwnerError::Deadline);
            }
            let current = parent.children();
            if current.len() > 1 {
                return Err(OwnerError::Ambiguous);
            }
            if current.len() != 1 || current[0].pid != pid || current[0].incarnation != incarnation || !child_live() || !parent_live() {
                return Err(OwnerError::ProofFailed);
            }
            if expired() {
                return Err(OwnerError::Deadline);
            }
            return Ok((pid, incarnation));
        }
        if verify() != Verdict::Verified {
            if expired() {
                return Err(OwnerError::Deadline);
            }
            return Err(OwnerError::ProofFailed);
        }
        if !parent_live() {
            return Err(OwnerError::ProofFailed);
        }
        std::thread::sleep(Duration::from_millis((deadline_at - now_ms()).clamp(0, 50) as u64));
    }
}

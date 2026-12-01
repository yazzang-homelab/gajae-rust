//! 폰에서 시작한 세션을 전용 tmux 세션의 창으로 연다(원본 `bridge/src/tmux.ts:1-229`, gm#58).
//!
//! 창은 `gjc --resume <id>`를 돌린다. gjc는 TUI로 시작한 세션의 기록을 첫 답 뒤에야 쓰고 ACP `session/load`는 그 기록으로
//! 세션을 찾으므로, 브리지는 세션을 ACP로 만들어(바로 기록됨) 놓은 뒤 TUI에 넘긴다.
//!
//! 브리지는 tmux 서버를 직접 띄우지 않는다. 모든 tmux 호출에 `-N`(tmux 3.2+)을 붙여, 확인과 창 만들기 사이에 서버가 사라져도
//! 다시 시작되지 않게 한다.
//!
//! 원본과 일부러 다른 점:
//! - 프로세스 생존 확인은 `process.kill(pid, 0)` 대신 `/proc/<pid>` 존재 여부로 한다(unsafe·libc 없이). procfs가 없는
//!   환경에서는 항상 "죽음"으로 판정한다.
//! - 원본 `TmuxLauncher` 생성자가 던지는 일반 `Error`는 `Result<_, RpcError>`(`RpcError::plain`)로 돌려준다.
//! - 창 생성 직렬화(원본 `#creating` 프라미스 체인)는 `tokio::sync::Mutex`로 옮겼다(대기 순서는 선착순).
//!
//! 셸 인용은 원본에 없다: tmux에 인자 배열로 넘기고, 형식 확장이 일어나는 `-c` 경로의 `#`만 `##`로 적는다.
//!
//! 미구현: 없음.
//!
//! hub 사용 규칙: `TmuxError`를 앱 오류로 바꿀 때는 원본 `hub.ts:1098-1103`과 같이
//! `RpcError::with_data(-32021, format!("새 세션을 tmux 창으로 열지 못했습니다({session_id}): {message}"), json!({"code": error.code.as_str()}))`
//! 로 한다. `TmuxError`가 아닌 오류면 `data.code`는 `"tmux_handoff_failed"`다.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::time::Instant;

use crate::rpc::RpcError;

/// 창 준비 대기의 기본 제한 시간(ms)(`tmux.ts:36`).
pub const DEFAULT_READY_TIMEOUT_MS: u64 = 30_000;
/// 준비 확인 간격(ms)(`tmux.ts:37`).
pub const POLL_MS: u64 = 200;
/// 창이 어느 세션을 위해 열렸는지 적는 창 옵션(`tmux.ts:41`).
pub const SESSION_TAG: &str = "@gjcm_session";
/// 조상 추적의 최대 깊이(`tmux.ts:73`).
const MAX_DEPTH: usize = 16;

/// tmux 사용 설정(`tmux.ts:14-21`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxOptions {
    /// 창을 모으는 tmux 세션 이름. 첫 창에서 만들어진다. `[A-Za-z0-9_-]+`만 허용.
    pub session: String,
    /// `tmux -L` 소켓 이름. 없으면 사용자 기본 서버.
    pub socket: Option<String>,
    /// 창 안의 gjc가 SDK endpoint를 낼 때까지 기다릴 시간(ms). 없으면 [`DEFAULT_READY_TIMEOUT_MS`].
    pub ready_timeout_ms: Option<u64>,
}

/// 창이 세션의 호스트가 되지 못한 이유(`tmux.ts:24`). 앱에는 -32021의 `data.code`로 간다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxFailure {
    /// `tmux_failed`
    TmuxFailed,
    /// `tmux_window_exited`
    TmuxWindowExited,
    /// `tmux_ready_timeout`
    TmuxReadyTimeout,
}

impl TmuxFailure {
    /// 원본 문자열 코드.
    pub fn as_str(self) -> &'static str {
        match self {
            TmuxFailure::TmuxFailed => "tmux_failed",
            TmuxFailure::TmuxWindowExited => "tmux_window_exited",
            TmuxFailure::TmuxReadyTimeout => "tmux_ready_timeout",
        }
    }
}

/// 원본 `TmuxError`(`tmux.ts:26-33`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxError {
    /// 실패 종류.
    pub code: TmuxFailure,
    /// 오류 문구(원문 그대로 앱에 간다).
    pub message: String,
}

impl TmuxError {
    fn new(code: TmuxFailure, message: impl Into<String>) -> TmuxError {
        TmuxError { code, message: message.into() }
    }
}

impl std::fmt::Display for TmuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TmuxError {}

/// 창이 열어 준 세션과 창의 작업 디렉터리(`tmux.ts:131`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedSession {
    /// 세션 id.
    pub session_id: String,
    /// 창의 현재 경로.
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pane {
    pane_pid: i64,
    session_id: String,
    cwd: String,
}

/// tmux 실행 결과(`tmux.ts:43-47`).
#[derive(Debug)]
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `^[A-Za-z0-9_-]+$`(`tmux.ts:39,43`).
fn is_name(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// ACP 명령에서 TUI 실행 명령을 만든다: `--mode=acp`(또는 `--mode`, `acp` 두 인자)만 뺀다(`tmux.ts:50-60`).
pub fn tui_command(acp_command: &[String]) -> Vec<String> {
    let mut argv = Vec::new();
    let mut i = 0;
    while i < acp_command.len() {
        let arg = &acp_command[i];
        if arg == "--mode=acp" {
            i += 1;
            continue;
        }
        if arg == "--mode" && acp_command.get(i + 1).map(String::as_str) == Some("acp") {
            i += 2;
            continue;
        }
        argv.push(arg.clone());
        i += 1;
    }
    argv
}

/// JS `Number(text)`가 정수일 때의 값(`Number.isInteger`). 빈 문자열은 JS처럼 0이다.
fn js_integer(text: &str) -> Option<i64> {
    let t = text.trim();
    if t.is_empty() {
        return Some(0);
    }
    let n: f64 = t.parse().ok()?;
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.0e15 { Some(n as i64) } else { None }
}

/// 부모 pid(`tmux.ts:62-73`). `/proc/<pid>/stat`는 `pid (comm) state ppid …`이고 comm에 공백·괄호가 들 수 있다.
/// procfs를 못 읽으면 `ps`에 묻는다(macOS).
fn parent_pid(pid: i64) -> Option<i64> {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            let close = stat.rfind(')')?;
            let rest = stat.get(close + 2..)?;
            js_integer(rest.split(' ').nth(1)?)
        }
        Err(_) => {
            let out = std::process::Command::new("ps").args(["-o", "ppid=", "-p", &pid.to_string()]).output().ok()?;
            let parent = js_integer(String::from_utf8_lossy(&out.stdout).trim())?;
            if parent > 0 { Some(parent) } else { None }
        }
    }
}

/// `pid`가 `ancestor`이거나 그 아래에서 도는지(런처가 gjc를 자식으로 띄우는 래퍼일 수 있다)(`tmux.ts:76-83`).
pub fn descends_from(pid: i64, ancestor: i64) -> bool {
    let mut current = Some(pid);
    for _ in 0..MAX_DEPTH {
        let Some(cur) = current else { return false };
        if cur <= 1 {
            return false;
        }
        if cur == ancestor {
            return true;
        }
        current = parent_pid(cur);
    }
    false
}

/// 프로세스가 살아 있는지(`tmux.ts:85-92`). 원본 `process.kill(pid, 0)`을 `/proc/<pid>` 존재 여부로 옮겼다.
pub fn alive(pid: i64) -> bool {
    pid > 0 && Path::new(&format!("/proc/{pid}")).exists()
}

/// endpoint 파일 내용에서 `pid`를 읽는다. 정수가 아니거나 JSON이 깨졌으면 `None`(`tmux.ts:222-228`).
pub fn endpoint_pid_from_text(text: &str) -> Option<i64> {
    let value: Value = serde_json::from_str(text).ok()?;
    let pid = value.get("pid")?;
    if let Some(i) = pid.as_i64() {
        return Some(i);
    }
    let f = pid.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 { Some(f as i64) } else { None }
}

/// endpoint 파일 `<cwd>/.gjc/state/sdk/<sid>.json`의 경로(`tmux.ts:134,177`).
pub fn endpoint_path(cwd: &str, session_id: &str) -> std::path::PathBuf {
    Path::new(cwd).join(".gjc").join("state").join("sdk").join(format!("{session_id}.json"))
}

/// endpoint 파일의 `pid`. 파일이 없거나 깨졌으면 `None`(`tmux.ts:222-228`).
pub fn read_endpoint_pid(file: &Path) -> Option<i64> {
    endpoint_pid_from_text(&std::fs::read_to_string(file).ok()?)
}

/// tmux 전체 인자(맨 앞 `tmux`, `-N`, 선택적 `-L <소켓>`, 이어서 `args`)(`tmux.ts:107`).
pub fn tmux_argv(socket: Option<&str>, args: &[String]) -> Vec<String> {
    let mut argv = vec!["tmux".to_string(), "-N".to_string()];
    if let Some(socket) = socket.filter(|s| !s.is_empty()) {
        argv.push("-L".to_string());
        argv.push(socket.to_string());
    }
    argv.extend(args.iter().cloned());
    argv
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// 새 창/세션을 만들 때 공통으로 붙는 인자: `-c <cwd> -e K=V… -P -F "#{pane_pid} #{pane_id}"`(`tmux.ts:162-164`).
/// tmux는 `-c`의 형식을 확장하므로 경로의 `#`은 `##`로 적는다.
pub fn start_args(cwd: &str, env: &[(String, String)]) -> Vec<String> {
    let mut args = vec!["-c".to_string(), cwd.replace('#', "##")];
    for (key, value) in env {
        args.push("-e".to_string());
        args.push(format!("{key}={value}"));
    }
    args.extend(strs(&["-P", "-F", "#{pane_pid} #{pane_id}"]));
    args
}

/// 세션이 이미 있을 때의 `new-window` 인자(`tmux.ts:167`). `command`는 TUI 명령 뒤에 `--resume <id>`를 붙인 것.
pub fn new_window_args(session: &str, start: &[String], command: &[String]) -> Vec<String> {
    let mut args = strs(&["new-window", "-d", "-t"]);
    args.push(format!("={session}:"));
    args.extend(start.iter().cloned());
    args.extend(command.iter().cloned());
    args
}

/// 세션이 없을 때의 `new-session` 인자(`tmux.ts:168`).
pub fn new_session_args(session: &str, start: &[String], command: &[String]) -> Vec<String> {
    let mut args = strs(&["new-session", "-d", "-s"]);
    args.push(session.to_string());
    args.extend(start.iter().cloned());
    args.extend(command.iter().cloned());
    args
}

/// 창 목록 인자(`tmux.ts:139`). 출력 한 줄은 `pane_pid\t경로\t세션표시`.
pub fn list_panes_args(session: &str) -> Vec<String> {
    let mut args = strs(&["list-panes", "-s", "-t"]);
    args.push(format!("={session}"));
    args.push("-F".to_string());
    args.push(format!("#{{pane_pid}}\t#{{pane_current_path}}\t#{{{SESSION_TAG}}}"));
    args
}

/// 창에 세션 표시를 다는 인자(`tmux.ts:174`).
pub fn set_tag_args(pane: &str, session_id: &str) -> Vec<String> {
    let mut args = strs(&["set-option", "-w", "-t"]);
    args.push(pane.to_string());
    args.push(SESSION_TAG.to_string());
    args.push(session_id.to_string());
    args
}

/// `list-panes` 출력을 해석한다. 세션 표시가 없거나 pid가 정수가 아닌 줄은 버린다(`tmux.ts:140-144`).
fn parse_panes(stdout: &str) -> Vec<Pane> {
    stdout
        .split('\n')
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let pid_text = parts.next().unwrap_or("");
            let cwd = parts.next().unwrap_or("");
            let session_id = parts.next().unwrap_or("");
            let pane_pid = js_integer(pid_text)?;
            if is_name(session_id) {
                Some(Pane { pane_pid, session_id: session_id.to_string(), cwd: cwd.to_string() })
            } else {
                None
            }
        })
        .collect()
}

/// `new-window`/`new-session`의 `-P` 출력 `"<pid> <pane_id>"`를 해석한다(`tmux.ts:171-173`). 어긋나면 `None`.
fn parse_created(stdout: &str) -> Option<(i64, String)> {
    let mut parts = stdout.split(' ');
    let pid = js_integer(parts.next().unwrap_or(""))?;
    let pane = parts.next().unwrap_or("");
    if pane.is_empty() { None } else { Some((pid, pane.to_string())) }
}

/// 준비 시간 초과 문구(`tmux.ts:196`). JS `Math.round(ms / 1000)`처럼 반올림한다.
fn ready_timeout_message(session: &str, timeout_ms: u64) -> String {
    format!("tmux 세션 {session}의 새 창에서 gjc가 {}초 안에 준비되지 않았습니다", (timeout_ms + 500) / 1000)
}

fn window_exited_message(session: &str) -> String {
    format!("tmux 세션 {session}의 새 창에서 gjc가 바로 끝났습니다")
}

/// 전용 tmux 세션에 창을 여는 런처(`tmux.ts:94-229`).
pub struct TmuxLauncher {
    options: TmuxOptions,
    tui: Vec<String>,
    env: Vec<(String, String)>,
    /// 창 생성을 한 번에 하나씩 하게 한다(원본 `#creating`).
    creating: tokio::sync::Mutex<()>,
}

impl TmuxLauncher {
    /// 런처를 만든다. `env`는 창 안으로 들어간다(tmux는 브리지가 아니라 서버의 환경을 주기 때문)(`tmux.ts:101-106`).
    /// 세션 이름이 `[A-Za-z0-9_-]+`가 아니면 원본처럼 일반 오류(`RpcError::plain`)다.
    pub fn new(options: TmuxOptions, tui: Vec<String>, env: Vec<(String, String)>) -> Result<TmuxLauncher, RpcError> {
        if !is_name(&options.session) {
            return Err(RpcError::plain(format!("tmux session name must match /^[A-Za-z0-9_-]+$/: {}", options.session)));
        }
        Ok(TmuxLauncher { options, tui, env, creating: tokio::sync::Mutex::new(()) })
    }

    /// tmux를 한 번 실행한다. 실행 자체가 실패하면 코드 -1과 그 메시지(`tmux.ts:106-115`).
    async fn run(&self, args: &[String]) -> Run {
        let argv = tmux_argv(self.options.socket.as_deref(), args);
        let (program, rest) = argv.split_first().map_or(("tmux", &argv[..0]), |(first, rest)| (first.as_str(), rest));
        let output = Command::new(program)
            .args(rest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await;
        match output {
            Ok(o) => Run {
                code: o.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&o.stdout).trim().to_string(),
                stderr: String::from_utf8_lossy(&o.stderr).trim().to_string(),
            },
            Err(error) => Run { code: -1, stdout: String::new(), stderr: error.to_string() },
        }
    }

    /// 지금 새 세션을 tmux로 보낼 수 없는 이유(tmux 없음, 서버 없음). 보낼 수 있으면 `None`(`tmux.ts:117-122`).
    pub async fn unavailable(&self) -> Option<String> {
        let listed = self.run(&strs(&["list-sessions", "-F", "#{session_name}"])).await;
        if listed.code == 0 {
            return None;
        }
        Some(if listed.stderr.is_empty() { format!("tmux list-sessions exited {}", listed.code) } else { listed.stderr })
    }

    /// 전용 세션의 새 창에서 `gjc --resume <session_id>`를 시작하고, 그 프로세스가 세션의 SDK endpoint를 낼 때까지 기다린다.
    /// 그러지 못하면 창을 지우고 `TmuxError`를 돌려준다(`tmux.ts:124-140`).
    pub async fn open(&self, session_id: &str, cwd: &str) -> Result<(), TmuxError> {
        if !is_name(session_id) {
            return Err(TmuxError::new(TmuxFailure::TmuxFailed, format!("tmux 창에 열 수 없는 세션 id입니다: {session_id}")));
        }
        // 창 만들기는 한 번에 하나씩이라 두 폰이 동시에 시작해도 tmux 세션이 둘 생기지 않는다. gjc를 기다리는 동안은 잡지 않는다.
        let (pane_pid, pane) = {
            let _guard = self.creating.lock().await;
            self.create(session_id, cwd).await?
        };
        if let Err(error) = self.wait_ready(session_id, cwd, pane_pid).await {
            self.run(&strs(&["kill-pane", "-t", &pane])).await;
            return Err(error);
        }
        Ok(())
    }

    /// 전용 세션의 창이 지금 `session_id`를 호스트하는지: 브리지가 그 id로 연 창이고 세션의 SDK endpoint가 그 창 안의
    /// 프로세스를 가리킨다. 브리지가 재시작된 뒤에도 자기 창을 알아본다(`tmux.ts:142-150`).
    pub async fn hosts(&self, session_id: &str, cwd: &str) -> bool {
        let Some(pid) = read_endpoint_pid(&endpoint_path(cwd, session_id)) else { return false };
        self.panes().await.iter().any(|pane| pane.session_id == session_id && descends_from(pid, pane.pane_pid))
    }

    /// 브리지가 연 창들의 세션 id와 작업 디렉터리: 브리지나 ACP가 재시작된 뒤 다시 불러올 목록(`tmux.ts:152-158`).
    pub async fn hosted_sessions(&self) -> Vec<HostedSession> {
        self.panes().await.into_iter().map(|p| HostedSession { session_id: p.session_id, cwd: p.cwd }).collect()
    }

    async fn panes(&self) -> Vec<Pane> {
        let listed = self.run(&list_panes_args(&self.options.session)).await;
        if listed.code != 0 {
            return Vec::new();
        }
        parse_panes(&listed.stdout)
    }

    /// 창을 만들고 세션 표시를 단다. 돌려주는 값은 `(pane_pid, pane_id)`(`tmux.ts:160-190`).
    async fn create(&self, session_id: &str, cwd: &str) -> Result<(i64, String), TmuxError> {
        let session = self.options.session.as_str();
        let start = start_args(cwd, &self.env);
        let mut command = self.tui.clone();
        command.push("--resume".to_string());
        command.push(session_id.to_string());
        let exists = self.run(&strs(&["has-session", "-t", &format!("={session}")])).await.code == 0;
        let created = if exists {
            self.run(&new_window_args(session, &start, &command)).await
        } else {
            self.run(&new_session_args(session, &start, &command)).await
        };
        let verb = if exists { "new-window" } else { "new-session" };
        if created.code != 0 {
            let why = if created.stderr.is_empty() { format!("exit {}", created.code) } else { created.stderr };
            return Err(TmuxError::new(TmuxFailure::TmuxFailed, format!("tmux {verb} 실패: {why}")));
        }
        let Some((pane_pid, pane)) = parse_created(&created.stdout) else {
            return Err(TmuxError::new(TmuxFailure::TmuxFailed, format!("tmux {verb}가 창 정보를 주지 않았습니다: {}", created.stdout)));
        };
        // 표시가 없으면 창을 다시 찾지 못해 그 도구 승인이 어느 폰에도 가지 않는다.
        let tagged = self.run(&set_tag_args(&pane, session_id)).await;
        if tagged.code != 0 {
            // 시작할 수 없는 명령(틀린 --gjc)은 표시가 닿기 전에 창째 사라진다.
            if !alive(pane_pid) {
                return Err(TmuxError::new(TmuxFailure::TmuxWindowExited, window_exited_message(session)));
            }
            self.run(&strs(&["kill-pane", "-t", &pane])).await;
            let why = if tagged.stderr.is_empty() { format!("exit {}", tagged.code) } else { tagged.stderr };
            return Err(TmuxError::new(TmuxFailure::TmuxFailed, format!("tmux 창에 세션 표시를 못 달았습니다: {why}")));
        }
        Ok((pane_pid, pane))
    }

    /// 창 안 프로세스가 endpoint를 낼 때까지 [`POLL_MS`] 간격으로 기다린다(`tmux.ts:192-211`).
    async fn wait_ready(&self, session_id: &str, cwd: &str, pane_pid: i64) -> Result<(), TmuxError> {
        let session = self.options.session.as_str();
        let endpoint = endpoint_path(cwd, session_id);
        let timeout_ms = self.options.ready_timeout_ms.unwrap_or(DEFAULT_READY_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        // ACP 호스트가 남긴 endpoint는 창 밖 프로세스를 가리킨다. pid마다 한 번만 확인한다.
        let mut foreign: HashSet<i64> = HashSet::new();
        while Instant::now() < deadline {
            if !alive(pane_pid) {
                return Err(TmuxError::new(TmuxFailure::TmuxWindowExited, window_exited_message(session)));
            }
            if let Some(pid) = read_endpoint_pid(&endpoint)
                && !foreign.contains(&pid) {
                    if descends_from(pid, pane_pid) {
                        return Ok(());
                    }
                    foreign.insert(pid);
                }
            tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
        }
        Err(TmuxError::new(TmuxFailure::TmuxReadyTimeout, ready_timeout_message(session, timeout_ms)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        strs(items)
    }

    #[test]
    fn tui_command는_두_표기의_acp_모드_인자를_빼고_나머지를_둔다() {
        assert_eq!(tui_command(&v(&["gjc", "--mode=acp"])), v(&["gjc"]));
        assert_eq!(
            tui_command(&v(&["/root/.local/bin/gjc", "--mode", "acp", "--model", "x"])),
            v(&["/root/.local/bin/gjc", "--model", "x"])
        );
        assert_eq!(tui_command(&v(&["gjc", "--mode", "rpc"])), v(&["gjc", "--mode", "rpc"]));
        // 끝에 홀로 남은 --mode는 그대로 둔다.
        assert_eq!(tui_command(&v(&["gjc", "--mode"])), v(&["gjc", "--mode"]));
    }

    #[test]
    fn 런처는_tmux가_이름을_바꿀_세션_이름을_거부한다() {
        let make = |name: &str| TmuxLauncher::new(TmuxOptions { session: name.into(), socket: None, ready_timeout_ms: None }, v(&["gjc"]), vec![]);
        assert!(make("gjc.m").is_err());
        assert!(make("a:b").is_err());
        assert!(make("").is_err());
        assert!(make("gjcm_2-x").is_ok());
        assert_eq!(make("a:b").err().map(|e| e.message), Some("tmux session name must match /^[A-Za-z0-9_-]+$/: a:b".to_string()));
    }

    #[test]
    fn tmux_인자는_n과_선택적_소켓을_앞에_붙인다() {
        assert_eq!(tmux_argv(None, &v(&["list-sessions"])), v(&["tmux", "-N", "list-sessions"]));
        assert_eq!(tmux_argv(Some("s1"), &v(&["list-sessions"])), v(&["tmux", "-N", "-L", "s1", "list-sessions"]));
        assert_eq!(tmux_argv(Some(""), &v(&["x"])), v(&["tmux", "-N", "x"]));
    }

    #[test]
    fn 새_세션과_새_창_인자는_경로의_샵을_두_개로_적고_환경을_e로_넘긴다() {
        let env = vec![("GJC_CODING_AGENT_DIR".to_string(), "/a b/agent".to_string())];
        let start = start_args("/w/#1", &env);
        assert_eq!(start, v(&["-c", "/w/##1", "-e", "GJC_CODING_AGENT_DIR=/a b/agent", "-P", "-F", "#{pane_pid} #{pane_id}"]));
        let command = v(&["gjc", "--resume", "abc"]);
        assert_eq!(
            new_window_args("gjcm", &start, &command),
            v(&["new-window", "-d", "-t", "=gjcm:", "-c", "/w/##1", "-e", "GJC_CODING_AGENT_DIR=/a b/agent", "-P", "-F", "#{pane_pid} #{pane_id}", "gjc", "--resume", "abc"])
        );
        assert_eq!(
            new_session_args("gjcm", &start_args("/w", &[]), &command),
            v(&["new-session", "-d", "-s", "gjcm", "-c", "/w", "-P", "-F", "#{pane_pid} #{pane_id}", "gjc", "--resume", "abc"])
        );
    }

    #[test]
    fn 창_목록과_표시_인자는_원본_형식이다() {
        assert_eq!(list_panes_args("gjcm"), v(&["list-panes", "-s", "-t", "=gjcm", "-F", "#{pane_pid}\t#{pane_current_path}\t#{@gjcm_session}"]));
        assert_eq!(set_tag_args("%3", "abc"), v(&["set-option", "-w", "-t", "%3", "@gjcm_session", "abc"]));
    }

    #[test]
    fn 창_목록은_표시가_없거나_pid가_틀린_줄을_버린다() {
        let out = "100\t/w\tabc\n200\t/x\t\n300\t/y\tbad.id\nzz\t/z\tq\n400\t/p q\tdef_1-2";
        assert_eq!(
            parse_panes(out),
            vec![
                Pane { pane_pid: 100, session_id: "abc".into(), cwd: "/w".into() },
                Pane { pane_pid: 400, session_id: "def_1-2".into(), cwd: "/p q".into() },
            ]
        );
        assert!(parse_panes("").is_empty());
    }

    #[test]
    fn 창_생성_출력은_pid와_pane_id가_모두_있어야_한다() {
        assert_eq!(parse_created("123 %4"), Some((123, "%4".to_string())));
        assert_eq!(parse_created("123"), None);
        assert_eq!(parse_created("123 "), None);
        assert_eq!(parse_created("x %4"), None);
    }

    #[test]
    fn endpoint_파일은_정수_pid만_읽고_없거나_깨지면_none이다() {
        assert_eq!(endpoint_pid_from_text(r#"{"version":1,"sessionId":"abc","pid":4242}"#), Some(4242));
        assert_eq!(endpoint_pid_from_text(r#"{"pid":4242.0}"#), Some(4242));
        assert_eq!(endpoint_pid_from_text(r#"{"pid":1.5}"#), None);
        assert_eq!(endpoint_pid_from_text(r#"{"pid":"12"}"#), None);
        assert_eq!(endpoint_pid_from_text(r#"{"sessionId":"abc"}"#), None);
        assert_eq!(endpoint_pid_from_text("{깨짐"), None);
        assert_eq!(endpoint_pid_from_text("null"), None);
        assert_eq!(endpoint_pid_from_text(""), None);
    }

    #[test]
    fn endpoint_파일을_디스크에서_읽는다() {
        let dir = std::env::temp_dir().join(format!("gjcm-tmux-ep-{}-{}", std::process::id(), "endpoint_disk"));
        let sdk = dir.join(".gjc").join("state").join("sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(sdk.join("abc.json"), r#"{"pid":77}"#).unwrap();
        std::fs::write(sdk.join("bad.json"), "{").unwrap();
        let cwd = dir.to_string_lossy().to_string();
        assert_eq!(read_endpoint_pid(&endpoint_path(&cwd, "abc")), Some(77));
        assert_eq!(read_endpoint_pid(&endpoint_path(&cwd, "bad")), None);
        assert_eq!(read_endpoint_pid(&endpoint_path(&cwd, "none")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 살아_있는_pid와_죽은_pid를_가른다() {
        assert!(alive(std::process::id() as i64));
        assert!(!alive(2_000_000_000));
        assert!(!alive(0));
        assert!(!alive(-5));
    }

    #[test]
    fn 자신은_자신과_부모의_자손이고_엉뚱한_조상의_자손은_아니다() {
        let me = std::process::id() as i64;
        assert!(descends_from(me, me));
        assert!(!descends_from(me, 2_000_000_000));
        if let Some(parent) = parent_pid(me)
            && parent > 1 {
                assert!(descends_from(me, parent));
            }
        // pid 1 이하는 조상 추적을 멈춘다.
        assert!(!descends_from(1, 1));
    }

    #[test]
    fn 준비_시간_초과_문구는_초를_반올림한다() {
        assert_eq!(ready_timeout_message("gjcm", 2000), "tmux 세션 gjcm의 새 창에서 gjc가 2초 안에 준비되지 않았습니다");
        assert_eq!(ready_timeout_message("gjcm", 2500), "tmux 세션 gjcm의 새 창에서 gjc가 3초 안에 준비되지 않았습니다");
        assert_eq!(ready_timeout_message("gjcm", 30_000), "tmux 세션 gjcm의 새 창에서 gjc가 30초 안에 준비되지 않았습니다");
    }

    #[test]
    fn 실패_종류의_원본_코드_문자열() {
        assert_eq!(TmuxFailure::TmuxFailed.as_str(), "tmux_failed");
        assert_eq!(TmuxFailure::TmuxWindowExited.as_str(), "tmux_window_exited");
        assert_eq!(TmuxFailure::TmuxReadyTimeout.as_str(), "tmux_ready_timeout");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn 열_수_없는_세션_id는_tmux를_부르기_전에_거부한다() {
        let launcher = TmuxLauncher::new(TmuxOptions { session: "gjcm".into(), socket: Some("gjcm-nonexistent-test".into()), ready_timeout_ms: None }, v(&["gjc"]), vec![]).unwrap();
        let error = launcher.open("a.b", "/tmp").await.unwrap_err();
        assert_eq!(error.code, TmuxFailure::TmuxFailed);
        assert_eq!(error.message, "tmux 창에 열 수 없는 세션 id입니다: a.b");
    }
}

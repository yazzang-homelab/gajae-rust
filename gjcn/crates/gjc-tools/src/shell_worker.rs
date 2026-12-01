//! 내장 셸(`pi-shell`)을 도는 프로세스 사슬. 원본 `exec/bash-shell-guardian.ts`·`bash-shell-supervisor.ts`·`bash-shell-worker.ts`
//! (`--internal-bash-shell-worker`·`--internal-bash-shell-supervisor`·`--internal-bash-shell-runtime`)의 Linux 경로를 옮겼다.
//!
//! 사슬: 호스트 → 감시자(guardian, 새 세션) → 감독자(supervisor, 새 세션·프로세스 그룹 리더) → 실행기(runtime, 같은 그룹). 실행기가 `pi_shell::Shell`을 쥔다.
//! 프로세스를 나누는 까닭(관찰되는 동작이 다르다):
//! - 명령이 셸 자신에게 보내는 신호(`kill -KILL $$`)는 실행기만 죽이고 호스트는 산다. 감독자가 신호 이름을 결과로 올린다(종료 코드 128+신호).
//! - 취소·시간 초과·셸 종료 뒤에 `setsid`로 빠져나간 손자까지 감독자(PR_SET_CHILD_SUBREAPER)와 감시자가 `/proc`·소유 장부로 찾아 죽인다.
//! - 호스트가 죽으면 표준 입력이 닫혀 사슬 전체가 정리된다.
//!
//! 원본과 다른 점: 원본은 Bun 런타임이고 여기는 같은 gjcn 실행 파일이다(`std::env::current_exe`, 시험에서는 `GJC_SHELL_WORKER_EXE`).
//! macOS(Darwin 조상 추적·`libproc`)·Windows 경로는 옮기지 않았다(이 재구현은 Unix 전용이다). 고치기 어려운 합성 신호(SIGSEGV·SIGBUS·SIGFPE·SIGILL)는
//! 감독자가 무시 처리기를 달지 않는다(달면 오류 명령이 무한 반복한다). 원본은 JS라 이 신호가 처리기로 가지 않는다.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, Mac};
use pi_shell::process::Process;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

pub const WORKER_ARG: &str = "--internal-bash-shell-worker";
pub const SUPERVISOR_ARG: &str = "--internal-bash-shell-supervisor";
pub const RUNTIME_ARG: &str = "--internal-bash-shell-runtime";
/// 시험에서 gjc-tools 시험 실행 파일이 아닌 gjcn을 사슬의 실행 파일로 쓰고 싶을 때.
pub const EXE_OVERRIDE_ENV: &str = "GJC_SHELL_WORKER_EXE";

/// 감독자가 다루는 프로토콜 한 줄의 최대 크기(원본 64 MiB).
pub(crate) const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;
/// 원본 `MAX_PENDING_LEDGER_ATTEMPTS`.
pub(crate) const MAX_PENDING_LEDGER_ATTEMPTS: u32 = 50;

// ─── 프로토콜(원본 bash-shell-worker-protocol.ts) ───

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimizerWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_capture_bytes: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimizer: Option<MinimizerWire>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunWire {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unset_env: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerWire {
    pub path: String,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Request {
    #[serde(rename_all = "camelCase")]
    Init {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<InitOptions>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ownership_ledger: Option<LedgerWire>,
    },
    Run { token: String, id: u64, options: RunWire },
    Abort { token: String, id: u64 },
    Close { token: String, id: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimizedWire {
    pub filter: String,
    pub text: String,
    pub original_text: String,
    pub input_bytes: u32,
    pub output_bytes: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimized: Option<MinimizedWire>,
    /// 격리 경계를 끝낸 POSIX 신호 이름.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Response {
    #[serde(rename_all = "camelCase")]
    Ready {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supervisor_pid: Option<u32>,
    },
    Chunk { token: String, id: u64, chunk: String },
    Result { token: String, id: u64, result: ResultWire },
    Void { token: String, id: u64 },
    Retiring { token: String, message: String },
    Error {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        message: String,
    },
}

// ─── 신호 ───

/// (이름, 번호). 원본 `os.constants.signals` 중 Linux에서 쓰는 것.
const SIGNALS: &[(&str, i32)] = &[
    ("SIGHUP", 1),
    ("SIGINT", 2),
    ("SIGQUIT", 3),
    ("SIGILL", 4),
    ("SIGTRAP", 5),
    ("SIGABRT", 6),
    ("SIGBUS", 7),
    ("SIGFPE", 8),
    ("SIGKILL", 9),
    ("SIGUSR1", 10),
    ("SIGSEGV", 11),
    ("SIGUSR2", 12),
    ("SIGPIPE", 13),
    ("SIGALRM", 14),
    ("SIGTERM", 15),
    ("SIGSTKFLT", 16),
    ("SIGCHLD", 17),
    ("SIGCONT", 18),
    ("SIGSTOP", 19),
    ("SIGTSTP", 20),
    ("SIGTTIN", 21),
    ("SIGTTOU", 22),
    ("SIGURG", 23),
    ("SIGXCPU", 24),
    ("SIGXFSZ", 25),
    ("SIGVTALRM", 26),
    ("SIGPROF", 27),
    ("SIGWINCH", 28),
    ("SIGIO", 29),
    ("SIGPWR", 30),
    ("SIGSYS", 31),
];

pub fn signal_number(name: &str) -> Option<i32> {
    SIGNALS.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

pub fn signal_name_of(number: i32) -> Option<&'static str> {
    SIGNALS.iter().find(|(_, v)| *v == number).map(|(n, _)| *n)
}

/// 원본 `signalFromExitCode`·`signalFromExit`: 종료 코드가 128을 넘으면 그 신호로 본다.
pub(crate) fn signal_from_exit_code(code: Option<i32>) -> Option<&'static str> {
    let code = code?;
    if code <= 128 {
        return None;
    }
    signal_name_of(code - 128)
}

/// 원본 `fatalCatchableSignals`에서 합성 신호를 뺀 번호들.
pub(crate) fn catchable_fatal_signals() -> Vec<i32> {
    const NON_FATAL: [i32; 10] = [17, 18, 9, 13, 19, 20, 21, 22, 23, 28];
    const SYNCHRONOUS: [i32; 4] = [4, 7, 8, 11];
    SIGNALS.iter().map(|(_, n)| *n).filter(|n| !NON_FATAL.contains(n) && !SYNCHRONOUS.contains(n)).collect()
}

extern "C" fn noop_handler(_signal: libc::c_int) {}

pub(crate) fn install_noop_fatal_handlers() {
    for signal in catchable_fatal_signals() {
        // SAFETY: `sigaction`은 0으로 채운 구조체에 비동기 신호에 안전한 빈 처리기를 걸 뿐이다. 반환값은 무시해도 된다(걸리지 않으면 기본 동작).
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = noop_handler as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

pub(crate) fn enable_child_subreaper() -> bool {
    // SAFETY: PR_SET_CHILD_SUBREAPER(36)는 정수 인자만 받는다.
    unsafe { libc::prctl(36, 1_u64, 0_u64, 0_u64, 0_u64) == 0 }
}

// ─── /proc 보조 ───

pub(crate) struct ProcStat {
    pub(crate) ppid: i32,
    pub(crate) state: char,
    pub(crate) start_time: u64,
}

/// `/proc/<pid>/stat`을 읽는다. 원본 `parseLinuxProcParentPid`·`parseLinuxProcStartTime`·`parseLinuxProcState`.
pub(crate) fn proc_stat(pid: i32) -> Option<ProcStat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm은 괄호 안에 공백·괄호가 들어갈 수 있어 마지막 `)` 뒤부터 센다.
    let rest = text.get(text.rfind(')')? + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(ProcStat { state: fields.first()?.chars().next()?, ppid: fields.get(1)?.parse().ok()?, start_time: fields.get(19)?.parse().ok()? })
}

pub(crate) fn proc_pids() -> Vec<i32> {
    std::fs::read_dir("/proc").map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()).collect()).unwrap_or_default()
}

/// 이 프로세스의 직계 자식(감독자·감시자가 부분 재수확자라 고아가 여기로 온다)을 죽인다. 원본 `reapLinuxSubreaperChildren`.
pub(crate) async fn reap_subreaper_children() {
    let me = std::process::id() as i32;
    for wave in 0..3 {
        tokio::time::sleep(Duration::from_millis(if wave == 0 { 5 } else { 25 })).await;
        for pid in proc_pids() {
            let Some(stat) = proc_stat(pid) else { continue };
            if stat.ppid != me {
                continue;
            }
            // 같은 사람을 두 번 읽어 pid 재사용을 거른다.
            let Some(again) = proc_stat(pid) else { continue };
            if again.start_time != stat.start_time || again.ppid != me {
                continue;
            }
            if let Some(owned) = Process::from_pid(pid)
                && owned.incarnation() == format!("linux:{}", stat.start_time)
            {
                owned.kill_tree(Some(9));
            }
        }
    }
}

/// 직계 자식 중 좀비를 수확한다(`runtime_pid`는 제외). 원본 `reapLinuxAdoptedZombies`.
pub(crate) fn reap_adopted_zombies(excluded: Option<i32>) {
    let me = std::process::id() as i32;
    for pid in proc_pids() {
        if Some(pid) == excluded {
            continue;
        }
        let Some(stat) = proc_stat(pid) else { continue };
        if stat.ppid != me || stat.state != 'Z' {
            continue;
        }
        let mut status = 0;
        // SAFETY: `status`는 살아 있는 지역 변수이고 WNOHANG이라 막히지 않는다.
        unsafe {
            libc::waitpid(pid, &mut status, libc::WNOHANG);
        }
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn random_hex(len: usize) -> String {
    let mut buf = vec![0u8; len];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    hex(&buf)
}

pub(crate) fn sign_ledger(token: &str, payload: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).unwrap_or_else(|_| unreachable!("HMAC은 어떤 길이의 키도 받는다"));
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// 다른 크레이트의 시험이 고른 사슬 실행 파일([`use_worker_exe`]).
static TEST_WORKER_EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// cargo 시험 실행 파일(`<target>/<프로필>/deps/<이름>-<해시>`)과 같은 프로필로 빌드된 gjcn(`<target>/<프로필>/gjcn`).
/// 시험 실행 파일은 `--internal-bash-shell-*` 인자를 모르므로 사슬은 이것으로 띄운다. 같은 프로필의
/// `cargo build -p gjc-cli`(release면 `--release`)가 먼저 있어야 한다.
pub fn test_sibling_gjcn() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let profile_dir = exe.parent().and_then(std::path::Path::parent).unwrap_or(std::path::Path::new("."));
    let path = profile_dir.join("gjcn");
    assert!(path.is_file(), "내장 셸 시험에는 같은 프로필의 gjcn이 필요하다: {} (cargo build -p gjc-cli 먼저)", path.display());
    path
}

/// 시험에서 사슬 실행 파일을 정한다(처음 한 번만 먹는다). 프로세스 환경을 바꾸지 않으려고 환경 변수 대신 쓴다.
pub fn use_worker_exe(path: std::path::PathBuf) {
    let _ = TEST_WORKER_EXE.set(path);
}

/// 실행 파일 경로: 환경 변수 덮어쓰기, 시험이 고른 것, 아니면 지금 실행 파일.
pub fn worker_exe() -> std::io::Result<std::path::PathBuf> {
    match std::env::var_os(EXE_OVERRIDE_ENV) {
        Some(p) if !p.is_empty() => Ok(p.into()),
        _ => match TEST_WORKER_EXE.get() {
            Some(p) => Ok(p.clone()),
            #[cfg(test)]
            None => Ok(test_sibling_gjcn()),
            #[cfg(not(test))]
            None => std::env::current_exe(),
        },
    }
}

/// 프로세스 인자가 사슬의 한 단계를 부르는 것이면 그 단계를 돌려 종료 코드를 준다. 아니면 `None`.
pub fn run_internal(arg: &str) -> Option<u8> {
    let entry: fn() -> u8 = match arg {
        WORKER_ARG => guardian_entry,
        SUPERVISOR_ARG => supervisor_entry,
        RUNTIME_ARG => runtime_entry,
        _ => return None,
    };
    Some(entry())
}

fn build_runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build().ok()
}

fn guardian_entry() -> u8 {
    build_runtime().map_or(1, |rt| rt.block_on(crate::shell_chain::guardian_main()))
}

fn supervisor_entry() -> u8 {
    build_runtime().map_or(1, |rt| rt.block_on(crate::shell_chain::supervisor_main()))
}

fn runtime_entry() -> u8 {
    build_runtime().map_or(1, |rt| rt.block_on(runtime_main()))
}

// ─── 실행기(원본 bash-shell-worker.ts) ───

async fn runtime_main() -> u8 {
    let (out_tx, mut out_rx) = mpsc::channel::<String>(1024);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.write_all(b"\n").await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let mut token: Option<String> = None;
    let mut shell: Option<Arc<pi_shell::Shell>> = None;
    let send = |out: &mpsc::Sender<String>, token: &Option<String>, build: &dyn Fn(String) -> Response| {
        let out = out.clone();
        let line = token.as_ref().map(|t| serde_json::to_string(&build(t.clone())).unwrap_or_default());
        async move {
            if let Some(line) = line {
                let _ = out.send(line).await;
            }
        }
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let request: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                send(&out_tx, &token, &|t| Response::Error { token: t, id: None, message: format!("Invalid shell worker request: {e}") }).await;
                continue;
            }
        };
        match request {
            Request::Init { token: t, options, ownership_ledger } => {
                token = Some(t);
                if shell.is_some() {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: None, message: "Shell worker was initialized more than once.".into() }).await;
                    continue;
                }
                let options = options.unwrap_or_default();
                let shell_options = pi_shell::ShellOptions {
                    session_env: options.session_env.map(|m| m.into_iter().collect()),
                    snapshot_path: options.snapshot_path,
                    minimizer: options.minimizer.map(|m| pi_shell::minimizer::MinimizerOptions {
                        enabled: m.enabled,
                        settings_path: m.settings_path,
                        settings_hash: m.settings_hash,
                        only: m.only,
                        except: m.except,
                        max_capture_bytes: m.max_capture_bytes,
                    }),
                    contained_process_group: true,
                    ownership_ledger_path: ownership_ledger.as_ref().map(|l| l.path.clone()),
                    ownership_ledger_token: ownership_ledger.map(|l| l.token),
                };
                shell = Some(Arc::new(pi_shell::Shell::new(Some(shell_options))));
                send(&out_tx, &token, &|t| Response::Ready { token: t, supervisor_pid: None }).await;
            }
            Request::Run { token: t, id, options } => {
                if token.as_deref() != Some(t.as_str()) {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: Some(id), message: "Invalid protocol token.".into() }).await;
                    continue;
                }
                let Some(shell) = shell.clone() else {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: Some(id), message: "Shell worker is not initialized.".into() }).await;
                    continue;
                };
                let (out, tk) = (out_tx.clone(), t);
                tokio::spawn(async move {
                    let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<String>();
                    let forward_out = out.clone();
                    let forward_token = tk.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(chunk) = chunk_rx.recv().await {
                            let line = serde_json::to_string(&Response::Chunk { token: forward_token.clone(), id, chunk }).unwrap_or_default();
                            if forward_out.send(line).await.is_err() {
                                break;
                            }
                        }
                    });
                    let run = pi_shell::ShellRunOptions {
                        command: options.command,
                        cwd: options.cwd,
                        env: options.env.map(|m| m.into_iter().collect()),
                        unset_env: options.unset_env,
                        timeout_ms: options.timeout_ms,
                    };
                    let outcome = shell.run(run, Some(chunk_tx), pi_shell::cancel::CancelToken::new(options.timeout_ms)).await;
                    // 청크가 모두 나간 뒤에 결과를 낸다(프로토콜 순서).
                    let _ = forwarder.await;
                    let response = match outcome {
                        Ok(r) => Response::Result {
                            token: tk,
                            id,
                            result: ResultWire {
                                exit_code: r.exit_code,
                                cancelled: r.cancelled,
                                timed_out: r.timed_out,
                                minimized: r.minimized.map(|m| MinimizedWire { filter: m.filter, text: m.text, original_text: m.original_text, input_bytes: m.input_bytes, output_bytes: m.output_bytes }),
                                signal: None,
                            },
                        },
                        Err(e) => Response::Error { token: tk, id: Some(id), message: e.to_string() },
                    };
                    let _ = out.send(serde_json::to_string(&response).unwrap_or_default()).await;
                });
            }
            Request::Abort { token: t, id } => {
                if token.as_deref() != Some(t.as_str()) {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: Some(id), message: "Invalid protocol token.".into() }).await;
                    continue;
                }
                let Some(shell) = shell.clone() else {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: Some(id), message: "Shell worker is not initialized.".into() }).await;
                    continue;
                };
                let (out, tk) = (out_tx.clone(), t);
                tokio::spawn(async move {
                    shell.abort().await;
                    let _ = out.send(serde_json::to_string(&Response::Void { token: tk, id }).unwrap_or_default()).await;
                });
            }
            Request::Close { token: t, id } => {
                if token.as_deref() != Some(t.as_str()) {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: Some(id), message: "Invalid protocol token.".into() }).await;
                    continue;
                }
                let Some(shell) = shell.clone() else {
                    send(&out_tx, &token, &|t| Response::Error { token: t, id: Some(id), message: "Shell worker is not initialized.".into() }).await;
                    continue;
                };
                shell.close().await;
                send(&out_tx, &token, &|t| Response::Void { token: t, id }).await;
                drop(out_tx);
                let _ = writer.await;
                return 0;
            }
        }
    }
    // 표준 입력이 닫혔다: 호스트가 사라졌다.
    if let Some(shell) = shell {
        shell.close().await;
    }
    0
}

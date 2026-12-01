//! bash `pty: true`의 로컬 PTY 세션과 도구→UI 다리.
//!
//! 원본 근거: `crates/pi-natives/src/pty.rs`의 `PtySession`(제어 채널·읽기 스레드·종료 수확),
//! `tools/bash-pty-selection.ts`의 `canUseInteractiveBashPty`, `tools/bash-interactive.ts`의
//! `runInteractiveBashPty`(실행은 도구가 소유하고 오버레이는 관찰자).
//!
//! 원본과 다른 점:
//! - 읽기 스레드 → 본문 채널이 무제한이다(원본은 1024 조각에서 버리고 손실 표지를 낸다).
//! - 종료 시 원본의 `ps::TerminationTargets`(손자 추적·정지→강제 종료) 대신 프로세스 그룹 SIGKILL만 보낸다.
//! - Windows ConPTY 갈래는 없다(이 재구현은 unix 전용).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// [`BashPtyBridge`]를 `SessionScope`에 심을 때의 확장 키.
pub const EXTENSION_KEY: &str = "bash-pty";

/// 원본 `PtyRunResult`.
#[derive(Debug, Clone, Default)]
pub struct PtyRunResult {
    /// 나간 종료 코드(죽여서 끝났거나 스폰 자체가 실패했으면 `None`).
    pub exit_code: Option<i32>,
    /// 신호·사용자 kill로 끝났다(시간 초과 포함, `timed_out`으로도 구분된다).
    pub cancelled: bool,
    /// 시간 제한으로 끝났다.
    pub timed_out: bool,
}

/// 원본 `PtyStartOptions`.
pub struct PtyStartOptions {
    pub command: String,
    pub cwd: Option<String>,
    /// 자식에 얹는 환경(`NON_INTERACTIVE_ENV` + 호출의 `env`; 부모 환경은 PTY 빌더가 이어받는다).
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    /// 없으면 시간 제한이 없다(원본 `timeoutMs`).
    pub timeout: Option<Duration>,
    pub cols: u16,
    pub rows: u16,
    /// 원본 `settings.getShellConfig().shell`(없으면 `sh`).
    pub shell: String,
}

/// PTY로 보내는 제어(원본 `ControlMessage`).
enum Control {
    Input(String),
    Resize { cols: u16, rows: u16 },
    Kill,
}

/// 한 번 쓰는 PTY 세션 손잡이(원본 `PtySession`). `write`·`resize`·`kill`은 어느 스레드에서나 부를 수 있다.
#[derive(Clone, Default)]
pub struct PtySession {
    control: Arc<Mutex<Option<mpsc::Sender<Control>>>>,
}

impl PtySession {
    pub fn new() -> Self {
        Self::default()
    }

    /// 명령을 PTY에서 시작하고 끝 결과를 한 번 보내는 수신기를 돌려준다.
    /// 출력 조각은 실행 스레드가 `on_chunk`로 순서대로 넘긴다(UTF-8 경계로 끊고, 깨진 바이트는 U+FFFD).
    /// 스폰 설정 자체가 실패하면 `on_chunk`에 `PTY error` 글을 흘리고 `exit_code` 없는 결과로 끝낸다
    /// (원본 `runInteractiveBashPty`의 `session.start().catch` 경로).
    pub fn start(&self, options: PtyStartOptions, mut on_chunk: impl FnMut(&str) + Send + 'static) -> Result<tokio::sync::oneshot::Receiver<PtyRunResult>, String> {
        let config = PtyRunConfig {
            command: options.command,
            cwd: options.cwd,
            env: options.env,
            unset_env: options.unset_env,
            timeout: options.timeout,
            cols: options.cols.clamp(20, 400),
            rows: options.rows.clamp(5, 200),
            shell: options.shell,
        };
        let (control_tx, control_rx) = mpsc::channel::<Control>();
        {
            let mut guard = lock(&self.control);
            if guard.is_some() {
                return Err("PTY session already running".to_string());
            }
            *guard = Some(control_tx);
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<PtyRunResult>();
        let core = self.control.clone();
        let spawn = std::thread::Builder::new().name("gjc-pty-run".into()).spawn(move || {
            let result = run_pty_sync(&config, &mut on_chunk, control_rx);
            *lock(&core) = None;
            let _ = done_tx.send(result);
        });
        if let Err(e) = spawn {
            *lock(&self.control) = None;
            return Err(format!("Failed to spawn PTY runner: {e}"));
        }
        Ok(done_rx)
    }

    fn send(&self, message: Control) -> Result<(), String> {
        let guard = lock(&self.control);
        let Some(tx) = guard.as_ref() else { return Err("PTY session is not running".to_string()) };
        tx.send(message).map_err(|_| "PTY session is no longer available".to_string())
    }

    /// PTY 표준 입력으로 바이트를 쓴다.
    pub fn write(&self, data: &str) -> Result<(), String> {
        self.send(Control::Input(data.to_string()))
    }

    /// PTY 크기를 바꾼다(원본 `resize`의 20..=400·5..=200 클램프).
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        self.send(Control::Resize { cols: cols.clamp(20, 400), rows: rows.clamp(5, 200) })
    }

    /// 명령을 강제로 끝낸다(원본 `kill`: 그룹 SIGKILL).
    pub fn kill(&self) -> Result<(), String> {
        self.send(Control::Kill)
    }
}

struct PtyRunConfig {
    command: String,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    unset_env: Vec<String>,
    timeout: Option<Duration>,
    cols: u16,
    rows: u16,
    shell: String,
}

/// 원본 `build_pty_command`: 셸 종류별로 실행 인자를 고른다.
fn build_pty_command(config: &PtyRunConfig) -> CommandBuilder {
    let shell = if config.shell.is_empty() { "sh" } else { config.shell.as_str() };
    let mut cmd = CommandBuilder::new(shell);
    let lower = shell.to_lowercase();
    if lower.ends_with("cmd.exe") || lower.ends_with("cmd") {
        cmd.arg("/c");
    } else if lower.contains("powershell") || lower.contains("pwsh") {
        cmd.arg("-Command");
    } else {
        cmd.arg("-lc");
    }
    cmd.arg(&config.command);
    if let Some(cwd) = &config.cwd {
        cmd.cwd(cwd);
    }
    for key in &config.unset_env {
        cmd.env_remove(key);
    }
    for (key, value) in &config.env {
        cmd.env(key, value);
    }
    cmd
}

const CONTROL_MESSAGES_PER_TICK: usize = 64;
const READER_EVENTS_PER_TICK: usize = 256;
/// 원본 `POST_CANCEL_DRAIN_TIMEOUT`·`POST_EXIT_DRAIN_TIMEOUT`.
const POST_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);
/// 원본 `FINAL_READER_DRAIN_TIMEOUT`.
const FINAL_READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
const TERMINATED_REAP_TIMEOUT: Duration = Duration::from_secs(2);
const LOOP_TICK: Duration = Duration::from_millis(16);
const REPLACEMENT: &str = "\u{FFFD}";

/// 실행 스레드: PTY를 열고 자식을 띄운 뒤 출력·제어·종료를 한 루프에서 돌린다(원본 `run_pty_sync`의 unix 부분).
fn run_pty_sync(config: &PtyRunConfig, on_chunk: &mut dyn FnMut(&str), control_rx: mpsc::Receiver<Control>) -> PtyRunResult {
    let pair = match native_pty_system().openpty(PtySize { rows: config.rows, cols: config.cols, pixel_width: 0, pixel_height: 0 }) {
        Ok(pair) => pair,
        Err(e) => {
            on_chunk(&format!("Failed to open PTY: {e}\n"));
            return PtyRunResult::default();
        }
    };
    let cmd = build_pty_command(config);
    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(child) => child,
        Err(e) => {
            on_chunk(&format!("Failed to spawn PTY command: {e}\n"));
            return PtyRunResult::default();
        }
    };
    drop(pair.slave);
    let master = pair.master;
    let mut writer = match master.take_writer() {
        Ok(writer) => writer,
        Err(e) => {
            on_chunk(&format!("Failed to open PTY writer: {e}\n"));
            let _ = child.kill();
            let _ = child.wait();
            return PtyRunResult::default();
        }
    };
    let mut reader = match master.try_clone_reader() {
        Ok(reader) => reader,
        Err(e) => {
            on_chunk(&format!("Failed to open PTY reader: {e}\n"));
            let _ = child.kill();
            let _ = child.wait();
            return PtyRunResult::default();
        }
    };
    #[cfg(unix)]
    let process_group_id = master.process_group_leader().filter(|pgid| *pgid > 0);
    #[cfg(not(unix))]
    let process_group_id: Option<i32> = None;

    // 읽기 스레드: UTF-8 경계로 조각을 잘라 본문 채널로 넘긴다(원본 reader 스레드).
    let (reader_tx, reader_rx) = mpsc::channel::<String>();
    let reader_thread = std::thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        let mut buf = [0u8; 65536];
        let emit = |tx: &mpsc::Sender<String>, text: &str| -> bool { text.is_empty() || tx.send(text.to_string()).is_ok() };
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    loop {
                        match std::str::from_utf8(&pending) {
                            Ok(text) => {
                                let text = text.to_string();
                                pending.clear();
                                if !emit(&reader_tx, &text) {
                                    return;
                                }
                                break;
                            }
                            Err(err) => {
                                let valid_up_to = err.valid_up_to();
                                if valid_up_to > 0 {
                                    // SAFETY: [..valid_up_to]는 유효 UTF-8이 보장된다.
                                    let text = unsafe { std::str::from_utf8_unchecked(&pending[..valid_up_to]) }.to_string();
                                    pending.drain(..valid_up_to);
                                    if !emit(&reader_tx, &text) {
                                        return;
                                    }
                                }
                                match err.error_len() {
                                    Some(invalid_len) => {
                                        pending.drain(..invalid_len);
                                        if !emit(&reader_tx, REPLACEMENT) {
                                            return;
                                        }
                                    }
                                    None => break,
                                }
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        for chunk in pending.utf8_chunks() {
            if !emit(&reader_tx, chunk.valid()) {
                return;
            }
            if !chunk.invalid().is_empty() && !emit(&reader_tx, REPLACEMENT) {
                return;
            }
        }
    });

    let terminate = |child: &mut Box<dyn portable_pty::Child + Send + Sync>, pgid: Option<i32>| {
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            let _ = pi_shell::process::kill_process_group(pgid, pi_shell::process::KILL_SIGNAL);
        }
        let _ = child.kill();
    };

    let deadline = config.timeout.map(|t| Instant::now() + t);
    let mut timed_out = false;
    let mut cancelled = false;
    let mut reader_done = false;
    let mut exit_code: Option<i32> = None;
    let mut terminate_requested = false;
    let mut drain_deadline: Option<Instant> = None;

    while exit_code.is_none() || !reader_done {
        if !terminate_requested && deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = true;
            terminate(&mut child, process_group_id);
            terminate_requested = true;
            drain_deadline = Some(Instant::now() + POST_DRAIN_TIMEOUT);
        }

        for _ in 0..CONTROL_MESSAGES_PER_TICK {
            match control_rx.try_recv() {
                Ok(Control::Input(data)) => {
                    let _ = writer.write_all(data.as_bytes());
                    let _ = writer.flush();
                }
                Ok(Control::Resize { cols, rows }) => {
                    let _ = master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
                }
                Ok(Control::Kill) => {
                    cancelled = true;
                    if !terminate_requested {
                        terminate(&mut child, process_group_id);
                        terminate_requested = true;
                        drain_deadline = Some(Instant::now() + POST_DRAIN_TIMEOUT);
                    }
                }
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }

        for _ in 0..READER_EVENTS_PER_TICK {
            match reader_rx.try_recv() {
                Ok(chunk) => on_chunk(&chunk),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    reader_done = true;
                    break;
                }
            }
        }

        if exit_code.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            exit_code = Some(i32::try_from(status.exit_code()).unwrap_or(i32::MAX));
            if !reader_done && drain_deadline.is_none() {
                drain_deadline = Some(Instant::now() + POST_DRAIN_TIMEOUT);
            }
        }

        if exit_code.is_some() && reader_done {
            break;
        }
        if let Some(d) = drain_deadline
            && Instant::now() >= d
        {
            break;
        }
        match reader_rx.recv_timeout(LOOP_TICK) {
            Ok(chunk) => on_chunk(&chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                reader_done = true;
                if exit_code.is_none() {
                    std::thread::sleep(LOOP_TICK);
                }
            }
        }
    }

    if exit_code.is_none() {
        let deadline = Instant::now() + TERMINATED_REAP_TIMEOUT;
        while exit_code.is_none() {
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = Some(i32::try_from(status.exit_code()).unwrap_or(i32::MAX));
            } else {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    // 해체: 쓰기를 끊고 마스터를 닫으면 읽기 스레드가 EOF를 본다.
    drop(writer);
    if exit_code.is_some() && !terminate_requested && !reader_done {
        terminate(&mut child, process_group_id);
    }
    if !reader_done {
        let finalize_deadline = Instant::now() + FINAL_READER_DRAIN_TIMEOUT;
        while Instant::now() < finalize_deadline {
            match reader_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(chunk) => on_chunk(&chunk),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    drop(master);
    if reader_done {
        let _ = reader_thread.join();
    }
    PtyRunResult { exit_code, cancelled, timed_out }
}

// ─── 도구→UI 다리(원본 `ctx.ui`) ───────────────────────────────

/// 오버레이가 표시·구동할 실행 상태(원본 `ui.custom` 안의 컴포넌트가 보는 것).
/// 세션·화면·끝 표지는 실행 스레드와 도구가 채우고, 앱은 관찰자로 읽는다.
#[derive(Clone)]
pub struct PtyView {
    /// 헤더에 적는 명령 줄.
    pub command: String,
    /// 입력 전달·크기 조정·강제 종료 손잡이.
    pub session: PtySession,
    /// 실행 스레드가 원시 조각을 먹이는 화면(원본 `@xterm/headless`; 여기서는 `vt100`).
    pub screen: Arc<Mutex<vt100::Parser>>,
    /// 끝 결과(도구가 채운다; 오버레이는 상태 배지와 닫기에 쓴다).
    pub end: Arc<Mutex<Option<PtyRunResult>>>,
    /// 뒤로 넘겨졌다(접힘): 오버레이를 떼고 입력 전달이 끝났다(원본 `detachObserver`).
    pub detached: Arc<AtomicBool>,
    /// 접기 단추(`app.tool.backgroundFold`)가 앞마당 명령을 뒤로 넘길 때 쓰는 장부. 없으면 접기가 안 된다.
    pub jobs: Option<Arc<gjc_core::jobs::JobHub>>,
}

/// 세션 하나의 PTY 오버레이 다리(원본 `ctx.ui`). 대화형 앱이 만들어 `SessionScope`에 심고
/// 매 `pump`에서 `take_request`로 요청을 가져가 오버레이를 띄운다.
pub struct BashPtyBridge {
    /// 로컬 오버레이(TUI)가 요청을 서비스한다(원본 `hasUI && ui`). 거짓이면 `pty` 호출은 일반 실행이다.
    local_ui: AtomicBool,
    request: Mutex<Option<PtyView>>,
    /// 앱이 본 호스트 터미널 크기(cols 상위 32비트·rows 하위). 시드 크기에만 쓴다.
    size: AtomicU64,
}

impl Default for BashPtyBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl BashPtyBridge {
    pub fn new() -> Self {
        Self { local_ui: AtomicBool::new(false), request: Mutex::new(None), size: AtomicU64::new(0) }
    }

    /// 대화형 앱이 오버레이를 서비스한다고 알린다(원본 `hasUI && ui`).
    pub fn set_local_ui(&self, local_ui: bool) {
        self.local_ui.store(local_ui, Ordering::SeqCst);
    }

    pub fn local_ui(&self) -> bool {
        self.local_ui.load(Ordering::SeqCst)
    }

    /// 호스트 터미널 크기를 새로 고친다(앱의 매 pump).
    pub fn set_size(&self, cols: usize, rows: usize) {
        self.size.store((cols as u64) << 32 | rows as u64, Ordering::Relaxed);
    }

    /// 원본 `initialPtySize`: `max(20, cols-2)`·`max(5, rows-4)`; 호스트 크기를 모르면 80x24로 잡는다.
    pub fn pty_seed_size(&self) -> (u16, u16) {
        let packed = self.size.load(Ordering::Relaxed);
        let (cols, rows) = if packed == 0 { (80usize, 24usize) } else { ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize) };
        (cols.saturating_sub(2).max(20) as u16, rows.saturating_sub(4).max(5) as u16)
    }

    /// 도구가 오버레이 요청을 올린다(원본 `ui.custom` 호출).
    pub fn post(&self, view: PtyView) {
        *lock(&self.request) = Some(view);
    }

    /// 앱이 오버레이를 띄울 요청을 가져간다.
    pub fn take_request(&self) -> Option<PtyView> {
        lock(&self.request).take()
    }
}

/// 원본 `canUseInteractiveBashPty`(`tools/bash-pty-selection.ts`): `pty` 인수가 참이고
/// `GJC_NO_PTY`/`PI_NO_PTY`가 `1`이 아니며 로컬 UI(`hasUI && ui`)가 있다.
pub fn can_use_interactive_bash_pty(pty: bool, bridge: Option<&BashPtyBridge>) -> bool {
    if !pty {
        return false;
    }
    if pty_disabled_env() {
        return false;
    }
    bridge.is_some_and(|b| b.local_ui())
}

/// 원본 `$pickenv("GJC_NO_PTY", "PI_NO_PTY") === "1"`: 먼저 잡힌 변수의 값이 `1`이면 PTY를 끈다.
fn pty_disabled_env() -> bool {
    ["GJC_NO_PTY", "PI_NO_PTY"].iter().find_map(std::env::var_os).is_some_and(|v| v == "1")
}

/// 원본 `normalizeCaptureChunk`: CR 계열 개행을 LF로 바꾼다(제어 문자 정리는 싱크의 sanitize가 한다).
pub fn normalize_capture_chunk(chunk: &str) -> String {
    if !chunk.contains('\r') {
        return chunk.to_string();
    }
    let mut out = String::with_capacity(chunk.len());
    let mut chars = chunk.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 선택_조건은_pty_로컬ui_환경_변수를_본다() {
        let bridge = BashPtyBridge::new();
        assert!(!can_use_interactive_bash_pty(true, Some(&bridge)), "로컬 UI가 없으면 일반 실행이다");
        bridge.set_local_ui(true);
        assert!(can_use_interactive_bash_pty(true, Some(&bridge)));
        assert!(!can_use_interactive_bash_pty(false, Some(&bridge)), "pty 인수가 없으면 일반 실행이다");
        assert!(!can_use_interactive_bash_pty(true, None), "다리 자체가 없으면 일반 실행이다");
    }

    #[test]
    fn 환경_변수로_pty를_끈다() {
        let bridge = BashPtyBridge::new();
        bridge.set_local_ui(true);
        unsafe { std::env::set_var("GJC_NO_PTY", "1") };
        assert!(!can_use_interactive_bash_pty(true, Some(&bridge)));
        unsafe { std::env::remove_var("GJC_NO_PTY") };
        unsafe { std::env::set_var("PI_NO_PTY", "1") };
        assert!(!can_use_interactive_bash_pty(true, Some(&bridge)));
        unsafe { std::env::remove_var("PI_NO_PTY") };
        assert!(can_use_interactive_bash_pty(true, Some(&bridge)));
    }

    #[test]
    fn 캡처_조각의_개행을_정규화한다() {
        assert_eq!(normalize_capture_chunk("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(normalize_capture_chunk("no-cr"), "no-cr");
    }

    #[test]
    fn 시드_크기는_호스트_크기에서_크롬을_뺀다() {
        let bridge = BashPtyBridge::new();
        assert_eq!(bridge.pty_seed_size(), (78, 20), "호스트가 없으면 80x24 기준");
        bridge.set_size(120, 40);
        assert_eq!(bridge.pty_seed_size(), (118, 36));
        bridge.set_size(10, 8);
        assert_eq!(bridge.pty_seed_size(), (20, 5), "원본의 최솟값 클램프");
    }

    #[test]
    fn pty_실행은_출력을_흘리고_종료_코드를_돌려준다() {
        let session = PtySession::new();
        let chunks = std::sync::Arc::new(Mutex::new(String::new()));
        let keep = chunks.clone();
        let done = session
            .start(
                PtyStartOptions {
                    command: "printf 'one\\ntwo\\n'; exit 3".to_string(),
                    cwd: Some("/tmp".to_string()),
                    env: BTreeMap::new(),
                    unset_env: Vec::new(),
                    timeout: Some(Duration::from_secs(10)),
                    cols: 80,
                    rows: 24,
                    shell: "sh".to_string(),
                },
                move |c| keep.lock().unwrap().push_str(c),
            )
            .unwrap();
        let result = done.blocking_recv().unwrap();
        assert_eq!(result.exit_code, Some(3));
        assert!(!result.cancelled && !result.timed_out);
        // PTY 출력은 `\r\n` 그대로 온다(줄바꿈 정규화는 싱크 쪽 `normalize_capture_chunk` 몫).
        assert!(chunks.lock().unwrap().contains("one\r\ntwo\r\n"), "{:?}", chunks.lock().unwrap());
    }

    #[test]
    fn pty_입력이_자식에게_닿는다() {
        let session = PtySession::new();
        let chunks = std::sync::Arc::new(Mutex::new(String::new()));
        let keep = chunks.clone();
        let done = session
            .start(
                PtyStartOptions {
                    command: "read -p 'name? ' x; echo got-$x".to_string(),
                    cwd: Some("/tmp".to_string()),
                    env: BTreeMap::new(),
                    unset_env: Vec::new(),
                    timeout: Some(Duration::from_secs(10)),
                    cols: 80,
                    rows: 24,
                    shell: "sh".to_string(),
                },
                move |c| keep.lock().unwrap().push_str(c),
            )
            .unwrap();
        session.write("bob\n").unwrap();
        let result = done.blocking_recv().unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(chunks.lock().unwrap().contains("got-bob"), "{:?}", chunks.lock().unwrap());
    }

    #[test]
    fn pty_kill은_취소_결과로_끝난다() {
        let session = PtySession::new();
        let done = session
            .start(
                PtyStartOptions {
                    command: "sleep 60".to_string(),
                    cwd: None,
                    env: BTreeMap::new(),
                    unset_env: Vec::new(),
                    timeout: Some(Duration::from_secs(30)),
                    cols: 80,
                    rows: 24,
                    shell: "sh".to_string(),
                },
                |_| {},
            )
            .unwrap();
        session.kill().unwrap();
        let result = done.blocking_recv().unwrap();
        assert!(result.cancelled && !result.timed_out);
    }

    #[test]
    fn pty_시간_제한은_timed_out으로_끝난다() {
        let session = PtySession::new();
        let done = session
            .start(
                PtyStartOptions {
                    command: "sleep 60".to_string(),
                    cwd: None,
                    env: BTreeMap::new(),
                    unset_env: Vec::new(),
                    timeout: Some(Duration::from_millis(200)),
                    cols: 80,
                    rows: 24,
                    shell: "sh".to_string(),
                },
                |_| {},
            )
            .unwrap();
        let result = done.blocking_recv().unwrap();
        assert!(result.timed_out);
    }
}

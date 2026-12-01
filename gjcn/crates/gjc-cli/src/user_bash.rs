//! 사용자 bash 실행과 기록. 원본 `AgentSession.executeBash`·`recordBashResult`(`session/agent-session.ts` 30264~30410)와 그가 부르는
//! `exec/bash-executor.ts`의 `executeBash`를 옮겼다. TUI의 `!명령`(`interactive/`)과 SDK 제어 `bash.execute`(`host_bash.rs`)가 같이 쓴다.
//!
//! 하는 일
//! - [`spawn`]: `bash -c <명령>`을 세션 cwd에서 돌린다. 환경은 원본 `NON_INTERACTIVE_ENV`에 `GJC_SESSION_ID`·`GJC_SESSION_CWD`
//!   (`buildGjcRuntimeSessionEnv({sessionFile: null, …})`)를 얹는다. 표준 출력·오류는 나오는 차례대로 한 줄기로 합친다.
//!   세션 하나의 사용자 명령은 한 줄로 선다(원본의 지속 셸 `run` 줄: 앞 명령이 끝나야 다음이 돈다). 기다리는 중에 취소하면 돌지 않고 끝난다.
//!   300초(`clampTimeout("bash")` 기본)가 지나면 프로세스 그룹을 죽이고 `Command timed out after 300 seconds`로 끝낸다.
//! - [`Collector`]: 출력 조각을 원본 `OutputSink`(`gjc_tools::sink`; 꼬리 50 KiB, 머리 20 KiB, 한 줄 768바이트)에 모아 [`BashResult`]를 만든다.
//!   취소·시간 초과는 출력 앞에 `[Command cancelled]` 줄이 붙고 종료 코드가 없다(원본 `sink.dump("Command cancelled")`). 신호로 죽은 명령은
//!   `exitCode`가 128+신호, `signal`이 `SIGTERM` 같은 이름이다(원본 실측).
//! - [`execution_message`]: 결과를 `bashExecution` 메시지(세션 엔트리와 같은 모양)로 만든다. 이력에 싣는 변환은 `gjc_session::bash_execution_to_llm`.
//!
//! 원본과 다른 점
//! - 원본은 brush 셸(지속 셸, 세션 스냅샷)로 돌려 `cd`·변수가 명령 사이에 이어지고 오류 문구가 brush 것이다. 여기는 명령마다 시스템 `bash -c`다.
//!   (`nonexistent_cmd`의 오류 문구가 `error: command not found: …`가 아니라 bash의 문구다.) 셸 접두사(`shell.prefix`)·분석기(`shellMinimizer`)·
//!   확장 `user_bash` 훅도 없다.
//! - 출력 상한은 설정(`tools.artifactHeadBytes`·`tools.outputMaxColumns`)을 읽지 않고 원본 기본값으로 고정이다. 이 경로는 산출물 발행기가 없어
//!   절단된 출력의 원본을 따로 저장하지 않는다(원본 `executeBash`가 `artifactPublisher`를 주지 않는 것과 같다).

use gjc_tools::meta::{OutputMeta, truncation_meta_from_summary};
use gjc_tools::sink::OutputSink;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// 원본 `clampTimeout("bash")`의 기본(300초).
pub const TIMEOUT: Duration = Duration::from_secs(300);
/// 원본 `DEFAULT_MAX_BYTES`: 꼬리 창.
const TAIL_BYTES: usize = 50 * 1024;
/// 원본 설정 `tools.artifactHeadBytes` 기본(20 KiB)과 `tools.outputMaxColumns` 기본(768).
const HEAD_BYTES: usize = 20 * 1024;
const MAX_COLUMNS: usize = 768;

pub enum BashMsg {
    Chunk(String),
    /// `timed_out`: 시간 초과로 죽였으면 그 기한(초).
    Done { exit_code: Option<i64>, signal: Option<String>, cancelled: bool, timed_out: Option<u64> },
}

pub struct BashJob {
    pub rx: Receiver<BashMsg>,
    handle: BashHandle,
}

/// 도는(또는 줄에서 기다리는) 명령을 끊는 손잡이. 결과를 받는 쪽([`BashJob::rx`])과 따로 들고 다닐 수 있다.
#[derive(Clone)]
pub struct BashHandle {
    pgid: Arc<Mutex<Option<i32>>>,
    cancelled: Arc<AtomicBool>,
}

impl BashJob {
    pub fn cancel(&self) {
        self.handle.cancel();
    }

    pub fn handle(&self) -> BashHandle {
        self.handle.clone()
    }
}

impl BashHandle {
    /// 프로세스 그룹 전체를 죽인다(원본 `session.abortBash`). 줄에서 기다리는 중이면 돌지 않고 곧 끝난다.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(pgid) = *lock(&self.pgid) {
            // SAFETY: 자식이 만든 프로세스 그룹에 SIGKILL을 보낸다.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
        GATE.wake();
    }

    /// 아직 프로세스를 띄우지 못했는가(줄에서 기다리는 중).
    pub fn is_queued(&self) -> bool {
        lock(&self.pgid).is_none() && !self.cancelled.load(Ordering::SeqCst)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 사용자 명령의 줄. 표를 받은 차례대로 돈다.
struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    next: u64,
    serving: u64,
    /// 차례가 오기 전에 취소한 표.
    skipped: BTreeSet<u64>,
}

static GATE: Gate = Gate { state: Mutex::new(GateState { next: 0, serving: 0, skipped: BTreeSet::new() }), cv: Condvar::new() };

impl Gate {
    fn ticket(&self) -> u64 {
        let mut s = lock(&self.state);
        let ticket = s.next;
        s.next += 1;
        ticket
    }

    fn wake(&self) {
        // 잠금을 한 번 거쳐야 기다리는 쪽이 깨우는 신호를 놓치지 않는다.
        drop(lock(&self.state));
        self.cv.notify_all();
    }

    /// 차례를 기다린다. 기다리는 동안 취소되면 표를 건너뛰게 하고 `false`.
    fn acquire(&self, ticket: u64, cancelled: &AtomicBool) -> bool {
        let mut s = lock(&self.state);
        loop {
            if cancelled.load(Ordering::SeqCst) {
                s.skipped.insert(ticket);
                Self::advance(&mut s);
                drop(s);
                self.cv.notify_all();
                return false;
            }
            if s.serving == ticket {
                return true;
            }
            s = self.cv.wait_timeout(s, Duration::from_millis(200)).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }

    fn release(&self, ticket: u64) {
        let mut s = lock(&self.state);
        if s.serving == ticket {
            s.serving += 1;
            Self::advance(&mut s);
        }
        drop(s);
        self.cv.notify_all();
    }

    /// 취소돼 건너뛰는 표를 넘긴다(앞 표가 아직 돌고 있으면 넘기지 않는다: 차례가 온 표만 `serving`이 된다).
    fn advance(s: &mut GateState) {
        while s.skipped.remove(&s.serving) {
            s.serving += 1;
        }
    }
}

fn pump(mut reader: impl Read + Send + 'static, tx: Sender<BashMsg>, cancelled: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // 멀티바이트 글자가 읽기 경계에서 잘리면 다음 읽기와 이어 붙인다.
        let mut carry: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    // 취소한 뒤에 읽은 조각은 버린다(원본 `acceptingChunks = false`).
                    if cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    carry.extend_from_slice(&buf[..n]);
                    let valid = match std::str::from_utf8(&carry) {
                        Ok(_) => carry.len(),
                        Err(e) => e.valid_up_to(),
                    };
                    if valid == 0 && carry.len() < 4 {
                        continue;
                    }
                    let take = if valid == 0 { carry.len() } else { valid };
                    let rest = carry.split_off(take);
                    let chunk = String::from_utf8_lossy(&carry).into_owned();
                    carry = rest;
                    if tx.send(BashMsg::Chunk(chunk)).is_err() {
                        break;
                    }
                }
            }
        }
        if !carry.is_empty() && !cancelled.load(Ordering::SeqCst) {
            let _ = tx.send(BashMsg::Chunk(String::from_utf8_lossy(&carry).into_owned()));
        }
    })
}

/// `bash -c <command>`를 `cwd`에서 돌린다. `session_id`는 환경 `GJC_SESSION_ID`로 간다. 줄을 서야 하면 앞 명령이 끝난 뒤에 돈다.
pub fn spawn(command: &str, cwd: &Path, session_id: Option<&str>) -> BashJob {
    spawn_with_timeout(command, cwd, session_id, TIMEOUT)
}

pub fn spawn_with_timeout(command: &str, cwd: &Path, session_id: Option<&str>, timeout: Duration) -> BashJob {
    let (tx, rx) = channel();
    let pgid = Arc::new(Mutex::new(None));
    let cancelled = Arc::new(AtomicBool::new(false));
    let job = BashJob { rx, handle: BashHandle { pgid: pgid.clone(), cancelled: cancelled.clone() } };
    let ticket = GATE.ticket();
    let (command, cwd, session_id) = (command.to_string(), cwd.to_path_buf(), session_id.map(str::to_string));
    std::thread::spawn(move || {
        if !GATE.acquire(ticket, &cancelled) {
            let _ = tx.send(BashMsg::Done { exit_code: None, signal: None, cancelled: true, timed_out: None });
            return;
        }
        run(&command, &cwd, session_id.as_deref(), timeout, &tx, &pgid, &cancelled);
        GATE.release(ticket);
    });
    job
}

fn run(command: &str, cwd: &Path, session_id: Option<&str>, timeout: Duration, tx: &Sender<BashMsg>, pgid: &Arc<Mutex<Option<i32>>>, cancelled: &Arc<AtomicBool>) {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(command).current_dir(cwd).stdin(Stdio::null()).process_group(0);
    // 표준 출력과 오류가 한 파이프를 같이 써서 쓰인 순서대로 합쳐진다(원본 brush 셸의 합쳐진 출력).
    let (merged_rx, merged_tx) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.send(BashMsg::Chunk(format!("Failed to start bash: {e}\n")));
            let _ = tx.send(BashMsg::Done { exit_code: None, signal: None, cancelled: false, timed_out: None });
            return;
        }
    };
    match merged_tx.try_clone() {
        Ok(err) => {
            cmd.stdout(Stdio::from(merged_tx)).stderr(Stdio::from(err));
        }
        Err(_) => {
            cmd.stdout(Stdio::from(merged_tx)).stderr(Stdio::null());
        }
    }
    for (k, v) in gjc_tools::bash::NON_INTERACTIVE_ENV {
        cmd.env(k, v);
    }
    // 부모의 수명 주기 요청 id를 물려주지 않는다(원본 `scrubInheritedLifecycleRequest`).
    cmd.env_remove("GJC_LIFECYCLE_REQUEST_ID");
    if let Some(id) = session_id {
        cmd.env("GJC_SESSION_ID", id);
    }
    cmd.env("GJC_SESSION_CWD", cwd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(BashMsg::Chunk(format!("Failed to start bash: {e}\n")));
            let _ = tx.send(BashMsg::Done { exit_code: None, signal: None, cancelled: false, timed_out: None });
            return;
        }
    };
    let pid = child.id() as i32;
    *lock(pgid) = Some(pid);
    // 띄우는 사이에 취소가 왔으면 바로 죽인다.
    if cancelled.load(Ordering::SeqCst) {
        // SAFETY: 방금 띄운 자식의 프로세스 그룹에 SIGKILL을 보낸다.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    // 쓰는 쪽은 `cmd`가 들고 있으니 놓아야 자식이 끝날 때 읽기가 끝난다.
    drop(cmd);
    let readers = vec![pump(merged_rx, tx.clone(), cancelled.clone())];
    // 시간 초과 감시: 끝나면 신호를 받아 곧 물러난다.
    let finished = Arc::new((Mutex::new(false), Condvar::new()));
    let timed_out = Arc::new(AtomicBool::new(false));
    let limit = timeout.as_secs_f64().round() as u64;
    let timer = {
        let (finished, timed_out, cancelled) = (finished.clone(), timed_out.clone(), cancelled.clone());
        std::thread::spawn(move || {
            let (done, cv) = &*finished;
            let guard = lock(done);
            let (guard, wait) = cv.wait_timeout_while(guard, timeout, |done| !*done).unwrap_or_else(std::sync::PoisonError::into_inner);
            if wait.timed_out() && !*guard {
                timed_out.store(true, Ordering::SeqCst);
                cancelled.store(true, Ordering::SeqCst);
                // SAFETY: 시간 초과한 자식의 프로세스 그룹에 SIGKILL을 보낸다.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
        })
    };
    let status = child.wait();
    {
        let (done, cv) = &*finished;
        *lock(done) = true;
        cv.notify_all();
    }
    let _ = timer.join();
    for r in readers {
        let _ = r.join();
    }
    let was_cancelled = cancelled.load(Ordering::SeqCst);
    let (exit_code, signal) = match status {
        // 취소·시간 초과로 죽인 것은 종료 코드도 신호도 없다(원본: `exitCode: undefined`).
        _ if was_cancelled => (None, None),
        Ok(s) => {
            use std::os::unix::process::ExitStatusExt;
            match (s.code(), s.signal()) {
                (Some(code), _) => (Some(i64::from(code)), None),
                // 원본 실측: 신호로 죽으면 `exitCode`가 128+신호, `signal`이 `SIGTERM` 같은 이름이다.
                (None, Some(n)) => (Some(128 + i64::from(n)), Some(format!("SIG{}", signal_name(n)))),
                (None, None) => (None, None),
            }
        }
        Err(_) => (None, None),
    };
    let _ = tx.send(BashMsg::Done { exit_code, signal, cancelled: was_cancelled, timed_out: timed_out.load(Ordering::SeqCst).then_some(limit) });
}

fn signal_name(n: i32) -> String {
    match n {
        libc::SIGHUP => "HUP".into(),
        libc::SIGINT => "INT".into(),
        libc::SIGQUIT => "QUIT".into(),
        libc::SIGILL => "ILL".into(),
        libc::SIGTRAP => "TRAP".into(),
        libc::SIGABRT => "ABRT".into(),
        libc::SIGBUS => "BUS".into(),
        libc::SIGFPE => "FPE".into(),
        libc::SIGKILL => "KILL".into(),
        libc::SIGUSR1 => "USR1".into(),
        libc::SIGSEGV => "SEGV".into(),
        libc::SIGUSR2 => "USR2".into(),
        libc::SIGPIPE => "PIPE".into(),
        libc::SIGALRM => "ALRM".into(),
        libc::SIGTERM => "TERM".into(),
        other => other.to_string(),
    }
}

/// 사용자 명령의 결과(원본 `BashResult`에서 기록과 응답이 쓰는 칸).
pub struct BashResult {
    pub output: String,
    pub exit_code: Option<i64>,
    pub signal: Option<String>,
    pub cancelled: bool,
    pub truncated: bool,
    /// `OutputMeta`(`truncationFromSummary`): 절단이 없으면 없다.
    pub meta: Option<OutputMeta>,
}

impl BashResult {
    /// SDK 제어 `bash.execute`의 응답 `result`(원본 `modes/runtime-init.ts` 339: 없는 칸은 JSON에서 빠진다).
    pub fn control_result(&self) -> Value {
        let mut out = Map::new();
        if let Some(code) = self.exit_code {
            out.insert("exitCode".into(), json!(code));
        }
        if let Some(signal) = &self.signal {
            out.insert("signal".into(), json!(signal));
        }
        out.insert("cancelled".into(), json!(self.cancelled));
        out.insert("output".into(), json!(self.output));
        out.insert("truncated".into(), json!(self.truncated));
        Value::Object(out)
    }
}

/// 출력 조각을 모아 [`BashResult`]를 만든다.
pub struct Collector {
    sink: OutputSink,
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector {
    pub fn new() -> Self {
        Self { sink: OutputSink::new(TAIL_BYTES, MAX_COLUMNS, None, "bash").with_head_bytes(HEAD_BYTES) }
    }

    pub fn push(&mut self, chunk: &str) {
        self.sink.push(chunk.as_bytes());
    }

    /// `Done`를 받아 결과로 닫는다. 취소·시간 초과는 출력 앞에 안내 줄이 붙는다.
    pub fn finish(self, exit_code: Option<i64>, signal: Option<String>, cancelled: bool, timed_out: Option<u64>) -> BashResult {
        let notice = if let Some(seconds) = timed_out {
            Some(format!("Command timed out after {seconds} seconds"))
        } else if cancelled {
            Some("Command cancelled".to_string())
        } else {
            None
        };
        let summary = self.sink.dump(notice.as_deref());
        let meta = truncation_meta_from_summary(&summary, false).map(|t| OutputMeta { truncation: Some(t), ..OutputMeta::default() });
        BashResult { output: summary.output, exit_code, signal, cancelled, truncated: summary.truncated, meta }
    }
}

/// 원본 `recordBashResult`가 만드는 `bashExecution` 메시지(세션 엔트리의 `message`와 같다).
/// 칸 차례는 원본 객체 리터럴과 같다: `excludeFromContext`는 호출자가 준 불리언 그대로 적힌다.
pub fn execution_message(command: &str, result: &BashResult, exclude_from_context: bool, timestamp: u64) -> Value {
    let mut m = Map::new();
    m.insert("role".into(), json!("bashExecution"));
    m.insert("command".into(), json!(command));
    m.insert("output".into(), json!(result.output));
    if let Some(code) = result.exit_code {
        m.insert("exitCode".into(), json!(code));
    }
    if let Some(signal) = &result.signal {
        m.insert("signal".into(), json!(signal));
    }
    m.insert("cancelled".into(), json!(result.cancelled));
    m.insert("truncated".into(), json!(result.truncated));
    if let Some(meta) = &result.meta {
        m.insert("meta".into(), serde_json::to_value(meta).unwrap_or(Value::Null));
    }
    m.insert("timestamp".into(), json!(timestamp));
    m.insert("excludeFromContext".into(), json!(exclude_from_context));
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish(job: &BashJob) -> (String, BashResult) {
        let mut collector = Collector::new();
        loop {
            match job.rx.recv_timeout(Duration::from_secs(20)).expect("명령이 끝나야 합니다") {
                BashMsg::Chunk(c) => collector.push(&c),
                BashMsg::Done { exit_code, signal, cancelled, timed_out } => {
                    let result = collector.finish(exit_code, signal, cancelled, timed_out);
                    return (result.output.clone(), result);
                }
            }
        }
    }

    /// 줄(`GATE`)이 프로세스 하나라 시험끼리 겹치면 차례가 섞인다.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        lock(&SERIAL)
    }

    fn dir() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    #[test]
    fn 출력과_종료_코드를_모은다() {
        let _serial = serial();
        let (out, r) = finish(&spawn("echo hi; echo err 1>&2; exit 3", &dir(), Some("sid")));
        assert_eq!(out, "hi\nerr\n");
        assert_eq!((r.exit_code, r.signal.as_deref(), r.cancelled, r.truncated), (Some(3), None, false, false));
    }

    #[test]
    fn 환경은_비대화형_값과_세션_값을_싣는다() {
        let _serial = serial();
        let (out, _) = finish(&spawn("echo \"[$PAGER] [$GJC_SESSION_ID] [$GJC_SESSION_CWD] [$GJC_SESSION_FILE]\"", &dir(), Some("sid-1")));
        assert_eq!(out, format!("[cat] [sid-1] [{}] []\n", dir().display()));
    }

    #[test]
    fn 신호로_죽으면_128_더하기_신호이고_이름이_붙는다() {
        let _serial = serial();
        let (_, r) = finish(&spawn("kill -TERM $$", &dir(), None));
        assert_eq!((r.exit_code, r.signal.as_deref(), r.cancelled), (Some(143), Some("SIGTERM"), false));
    }

    #[test]
    fn 취소하면_안내_줄과_함께_종료_코드가_없다() {
        let _serial = serial();
        let job = spawn("echo start; sleep 30; echo never", &dir(), None);
        std::thread::sleep(Duration::from_millis(500));
        job.cancel();
        let (out, r) = finish(&job);
        assert_eq!(out, "[Command cancelled]\nstart\n");
        assert_eq!((r.exit_code, r.signal, r.cancelled), (None, None, true));
    }

    #[test]
    fn 시간이_지나면_시간_초과_안내로_끝난다() {
        let _serial = serial();
        let (out, r) = finish(&spawn_with_timeout("sleep 30", &dir(), None, Duration::from_secs(1)));
        assert_eq!(out, "[Command timed out after 1 seconds]\n");
        assert!(r.cancelled && r.exit_code.is_none());
    }

    #[test]
    fn 겹쳐_부르면_차례로_돌고_줄에서_취소하면_돌지_않는다() {
        let _serial = serial();
        let first = spawn("sleep 1; echo one", &dir(), None);
        let second = spawn("echo two", &dir(), None);
        let third = spawn("echo three", &dir(), None);
        assert!(second.handle().is_queued(), "앞 명령이 도는 동안 뒤 명령은 줄에서 기다린다");
        second.cancel();
        let (out2, r2) = finish(&second);
        assert_eq!((out2.as_str(), r2.cancelled), ("[Command cancelled]\n", true), "줄에서 취소한 명령은 돌지 않고 안내만 남긴다");
        assert_eq!(finish(&first).0, "one\n");
        assert_eq!(finish(&third).0, "three\n", "취소된 표를 건너뛰고 다음 명령이 돈다");
    }

    #[test]
    fn 긴_출력은_가운데가_빠지고_절단_메타가_붙는다() {
        let _serial = serial();
        let (out, r) = finish(&spawn("seq 1 30000", &dir(), None));
        assert!(r.truncated && out.contains("lines elided"), "{}", &out[..200.min(out.len())]);
        let t = r.meta.and_then(|m| m.truncation).expect("절단 메타");
        assert_eq!((t.total_lines, t.total_bytes), (30001, 168_894));
        assert!(t.elided_bytes.is_some() && t.head_range.is_some() && t.tail_range.is_some());
    }

    #[test]
    fn 메시지는_원본_칸을_갖고_없는_칸은_뺀다() {
        let result = BashResult { output: "x\n".into(), exit_code: None, signal: None, cancelled: true, truncated: false, meta: None };
        let m = execution_message("sleep 1", &result, true, 5);
        assert_eq!(m, json!({"role": "bashExecution", "command": "sleep 1", "output": "x\n", "cancelled": true, "truncated": false, "timestamp": 5, "excludeFromContext": true}));
        assert_eq!(result.control_result(), json!({"cancelled": true, "output": "x\n", "truncated": false}));
    }
}

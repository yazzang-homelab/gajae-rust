//! eval·python 도구의 파이썬 커널(원본 `eval/py/kernel.ts`).
//!
//! 원본도 ipykernel을 쓰지 않는다: 표준 라이브러리만 쓰는 자기완결 NDJSON 러너(`runner.py`, 원본 사본)를 하위 프로세스로 띄우고
//! 표준 입출력의 줄 단위 JSON 프레임으로 말한다. 이 모듈은 그 프로토콜의 호스트 쪽이다.
//! 호스트 쪽 파이썬은 호스트에 이미 있는 `python`/`python3`를 쓴다.
//!
//! 미구현: `text/html`만 있는 표시물(`htmlToBasicMarkdown`은 JS 패키지 turndown), 커널을 죽였을 때 붙는 충돌 보고서(`writeCrashReport`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio_util::sync::CancellationToken;

pub(crate) const RUNNER_PY: &str = include_str!("../assets/eval/py/runner.py");
pub(crate) const PRELUDE_PY: &str = include_str!("../assets/eval/py/prelude.py");
/// 원본 `INTERRUPT_ESCALATION_MS`: SIGINT 뒤 `done`을 기다리는 시간. 넘으면 커널을 죽인다.
const INTERRUPT_ESCALATION: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// 러너 스크립트를 임시 폴더에 한 번 쓴다(원본 `runner-artifact.ts`: 0700 폴더, 0600 파일).
fn runner_script() -> std::io::Result<&'static PathBuf> {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    if let Some(p) = PATH.get() {
        return Ok(p);
    }
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let dir = std::env::temp_dir().join(format!("gjc-python-runner-{}", std::process::id()));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let path = dir.join("runner.py");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    std::io::Write::write_all(&mut file, RUNNER_PY.as_bytes())?;
    Ok(PATH.get_or_init(|| path))
}

/// 한 번 실행의 끝 상태(원본 `KernelExecuteResult`).
#[derive(Debug, Default)]
pub struct ExecResult {
    pub status_ok: bool,
    pub error_value: Option<String>,
    pub cancelled: bool,
    pub timed_out: bool,
    pub kernel_killed: bool,
}

/// `execute`의 입력.
pub struct ExecOptions<'a> {
    pub cancel: &'a CancellationToken,
    pub timeout: Option<Duration>,
    pub silent: bool,
    pub on_chunk: &'a mut (dyn FnMut(&str) + Send),
    pub on_display: &'a mut (dyn FnMut(Value) + Send),
}

pub struct PyKernel {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    pub instance_id: String,
    alive: bool,
    stderr_tail: Arc<Mutex<String>>,
}

fn normalize_display_text(text: &str) -> String {
    if text.ends_with('\n') { text.to_string() } else { format!("{text}\n") }
}

/// 원본 `renderKernelDisplay`: MIME 묶음을 글과 구조화된 출력으로 푼다.
pub fn render_display(content: &Value) -> (String, Vec<Value>) {
    let data = content.get("data").filter(|d| !d.is_null()).unwrap_or(content);
    let mut outputs = Vec::new();
    if let Some(status) = data.get("application/x-gjc-status") {
        if status.is_object() && status.get("op").is_some() {
            outputs.push(json!({"type": "status", "event": status}));
        }
        return (String::new(), outputs);
    }
    for (mime, key) in [("image/png", "image/png"), ("image/jpeg", "image/jpeg")] {
        if let Some(s) = data.get(key).and_then(Value::as_str) {
            outputs.push(json!({"type": "image", "data": s, "mimeType": mime}));
        }
    }
    if let Some(v) = data.get("application/json") {
        outputs.push(json!({"type": "json", "data": v}));
    }
    if let Some(s) = data.get("text/markdown").and_then(Value::as_str) {
        outputs.push(json!({"type": "markdown"}));
        return (normalize_display_text(s), outputs);
    }
    if let Some(s) = data.get("text/plain").and_then(Value::as_str) {
        return (normalize_display_text(s), outputs);
    }
    (String::new(), outputs)
}

fn build_init_script(cwd: &Path, env: &BTreeMap<String, String>) -> String {
    [
        "import os, sys".to_string(),
        format!("__gjc_cwd = {}", Value::String(cwd.to_string_lossy().into_owned())),
        "os.chdir(__gjc_cwd)".to_string(),
        format!("__gjc_env = {}", serde_json::to_string(env).unwrap_or_else(|_| "{}".into())),
        "for __gjc_key, __gjc_val in __gjc_env.items():\n    os.environ[__gjc_key] = __gjc_val".to_string(),
        "if __gjc_cwd not in sys.path:\n    sys.path.insert(0, __gjc_cwd)".to_string(),
    ]
    .join("\n")
}

impl PyKernel {
    /// 원본 `PythonKernel.start`: 러너를 띄우고 초기화 스크립트와 prelude를 조용히 돌린다. `spawn_env`는 러너 프로세스 환경 전체,
    /// `extra_env`는 초기화 스크립트가 `os.environ`에 넣는 값(`PI_SESSION_FILE` 등)이다.
    pub async fn start(cwd: &Path, python: &Path, spawn_env: &BTreeMap<String, String>, extra_env: &BTreeMap<String, String>, cancel: &CancellationToken, budget: Option<Duration>) -> Result<Self, String> {
        let script = runner_script().map_err(|e| e.to_string())?;
        let mut env = spawn_env.clone();
        env.extend(extra_env.clone());
        env.insert("PYTHONUNBUFFERED".into(), "1".into());
        env.insert("PYTHONIOENCODING".into(), "utf-8".into());
        let mut cmd = tokio::process::Command::new(python);
        // 러너를 새 프로세스 그룹 우두머리로 띄워 SIGINT/SIGTERM이 전경 매직 하위 프로세스까지 닿게 한다(원본 `detached: true`).
        cmd.arg("-u").arg(script).current_dir(cwd).env_clear().envs(&env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let stdin = child.stdin.take();
        let lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
        let stderr_tail: Arc<Mutex<String>> = Arc::default();
        if let Some(mut err) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    t.push_str(&String::from_utf8_lossy(buf.get(..n).unwrap_or_default()));
                    if t.len() > 4096 {
                        let cut = t.len() - 4096;
                        let cut = (cut..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(t.len());
                        *t = t.get(cut..).unwrap_or("").to_string();
                    }
                }
            });
        }
        let mut kernel = Self { child, stdin, lines, instance_id: crate::eval_js::random_uuid(), alive: true, stderr_tail };
        let startup = budget.map_or(STARTUP_TIMEOUT, |b| b.min(STARTUP_TIMEOUT));
        let steps = [(build_init_script(cwd, extra_env), "Python kernel init"), (PRELUDE_PY.to_string(), "Python kernel prelude")];
        for (code, label) in steps {
            if let Err(e) = kernel.execute_with_budget(&code, cancel, startup, label).await {
                kernel.shutdown().await;
                return Err(e);
            }
        }
        Ok(kernel)
    }

    async fn execute_with_budget(&mut self, code: &str, cancel: &CancellationToken, budget: Duration, label: &str) -> Result<(), String> {
        let token = cancel.child_token();
        let mut sink_chunk = |_: &str| {};
        let mut sink_display = |_: Value| {};
        let result = self.execute(code, ExecOptions { cancel: &token, timeout: Some(budget), silent: true, on_chunk: &mut sink_chunk, on_display: &mut sink_display }).await;
        if result.cancelled {
            return Err(if result.timed_out { format!("{label} timed out") } else { format!("{label} cancelled") });
        }
        if !result.status_ok {
            return Err(format!("{label} failed: {}", result.error_value.unwrap_or_else(|| "Python kernel init failed".into())));
        }
        Ok(())
    }

    pub fn is_alive(&self) -> bool {
        self.alive
    }

    pub fn peek_stderr(&self) -> String {
        self.stderr_tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn signal_group(&self, signal: i32) {
        if let Some(pid) = self.child.id() {
            // SAFETY: 러너 프로세스 그룹에만 신호를 보낸다(pid는 `process_group(0)`으로 만든 그룹 우두머리).
            unsafe { libc::kill(-(pid as i32), signal) };
        }
    }

    /// 원본 `PythonKernel.shutdown`: `exit` 요청, 1초 뒤 SIGTERM, 또 1초 뒤 SIGKILL.
    pub async fn shutdown(&mut self) {
        self.alive = false;
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"{\"type\":\"exit\"}\n").await;
            let _ = stdin.shutdown().await;
        }
        for signal in [None, Some(libc::SIGTERM), Some(libc::SIGKILL)] {
            if let Some(s) = signal {
                self.signal_group(s);
            }
            if tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await.is_ok() {
                return;
            }
        }
    }

    /// 원본 `PythonKernel.execute`.
    pub async fn execute(&mut self, code: &str, opts: ExecOptions<'_>) -> ExecResult {
        let mut result = ExecResult { status_ok: true, ..Default::default() };
        if !self.alive {
            result.status_ok = false;
            result.error_value = Some("Python kernel is not running".into());
            return result;
        }
        let msg_id = crate::eval_js::random_uuid();
        let payload = json!({"id": msg_id, "code": code, "silent": opts.silent, "storeHistory": !opts.silent});
        let written = match self.stdin.as_mut() {
            Some(stdin) => stdin.write_all(format!("{payload}\n").as_bytes()).await.and(stdin.flush().await),
            None => Err(std::io::Error::other("stdin closed")),
        };
        if let Err(e) = written {
            result.cancelled = true;
            result.status_ok = false;
            result.error_value = Some(e.to_string());
            return result;
        }
        let timer = match opts.timeout {
            Some(t) if !t.is_zero() => tokio::time::sleep(t),
            _ => tokio::time::sleep(Duration::from_secs(60 * 60 * 24 * 365)),
        };
        tokio::pin!(timer);
        let mut cancel_requested = false;
        let escalation = tokio::time::sleep(Duration::from_secs(60 * 60 * 24 * 365));
        tokio::pin!(escalation);
        loop {
            tokio::select! {
                _ = opts.cancel.cancelled(), if !cancel_requested => {
                    result.cancelled = true;
                    cancel_requested = true;
                    self.signal_group(libc::SIGINT);
                    escalation.as_mut().reset(tokio::time::Instant::now() + INTERRUPT_ESCALATION);
                }
                _ = timer.as_mut(), if !cancel_requested => {
                    result.timed_out = true;
                    result.cancelled = true;
                    cancel_requested = true;
                    self.signal_group(libc::SIGINT);
                    escalation.as_mut().reset(tokio::time::Instant::now() + INTERRUPT_ESCALATION);
                }
                _ = escalation.as_mut(), if cancel_requested => {
                    // SIGINT를 무시했다: 커널을 죽이고 다음 호출에서 새로 만든다.
                    result.kernel_killed = true;
                    result.status_ok = false;
                    self.shutdown().await;
                    return result;
                }
                line = self.lines.next_line() => {
                    let Ok(Some(line)) = line else {
                        let _ = self.child.wait().await;
                        self.alive = false;
                        result.cancelled = true;
                        result.status_ok = false;
                        result.kernel_killed = true;
                        return result;
                    };
                    let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
                    if frame["id"].as_str() != Some(msg_id.as_str()) {
                        continue;
                    }
                    match frame["type"].as_str().unwrap_or("") {
                        "stdout" | "stderr" => {
                            let text = frame["data"].as_str().unwrap_or("");
                            if !text.is_empty() {
                                (opts.on_chunk)(text);
                            }
                        }
                        "display" | "result" => {
                            let bundle = if frame["bundle"].is_object() { frame["bundle"].clone() } else { json!({}) };
                            let (text, outputs) = render_display(&bundle);
                            if !text.is_empty() {
                                (opts.on_chunk)(&text);
                            }
                            for output in outputs {
                                (opts.on_display)(output);
                            }
                        }
                        "error" => {
                            let traceback: Vec<String> = frame["traceback"].as_array().map(|a| a.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)).collect()).unwrap_or_default();
                            let name = frame["ename"].as_str().unwrap_or("Error");
                            let value = frame["evalue"].as_str().unwrap_or("");
                            result.status_ok = false;
                            result.error_value = Some(value.to_string());
                            let message = if traceback.is_empty() { format!("{name}: {value}\n") } else { format!("{}\n", traceback.join("\n")) };
                            (opts.on_chunk)(&message);
                        }
                        "done" => {
                            if frame["status"] == "error" && result.status_ok {
                                result.status_ok = false;
                            }
                            if frame["cancelled"].as_bool() == Some(true) {
                                result.cancelled = true;
                            }
                            return result;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

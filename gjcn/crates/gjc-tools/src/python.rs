//! `python` 도구: 세션마다 하나인 지속 파이썬 커널에 코드를 돌린다(원본 `tools/python.ts`).
//! 호출마다 `<cwd>/.gjc/_session-<id>/ipykernels/<시각>-<커널 id>/transcript.jsonl`에 기록을 덧붙인다(`gjc-runtime/python-transcript.ts`).
//!
//! # 미구현
//! - 세션 해체 추적(`trackEvalExecution`·`assertEvalExecutionAllowed`·`registerSessionCleanup`)과 기록 덧붙이기의 감사 로그(`maybeAudit`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};

use crate::eval_bridge::{CellRun, ToolLookup};
use crate::eval_py_exec::{PyBackend, PyRun};

const DESCRIPTION: &str = include_str!("../prompts/python.md");
const SCHEMA: &str = include_str!("../prompts/python.schema.json");
const NO_SESSION_ERROR: &str = "Python requires a GJC session id. Start or resume a session before using this tool.";

/// 원본 `encodeSessionSegment`: `encodeURIComponent` 후 `.`을 `%2E`로.
fn encode_segment(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            b'.' => out.push_str("%2E"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn ipykernels_dir(cwd: &Path, session_id: &str) -> PathBuf {
    cwd.join(".gjc").join(format!("_session-{}", encode_segment(session_id))).join("ipykernels")
}

/// 1970-01-01부터의 일수를 (년, 월, 일)로(Howard Hinnant의 civil_from_days).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((yoe + era * 400) + i64::from(m <= 2), m, d)
}

/// (`YYYYMMDDTHHMMSSZ`, ISO-8601 밀리초 `Z`). 원본 `transcriptDirectoryName`·`Date#toISOString`.
fn now_stamps() -> (String, String) {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let (secs, milli) = (ms.div_euclid(1000), ms.rem_euclid(1000));
    let (y, mo, d) = civil(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    let (h, mi, s) = (t / 3600, t % 3600 / 60, t % 60);
    (format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z"), format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z"))
}

/// 원본은 도구 겉싸개가 `details`가 없는 결과에 빈 객체를 붙인다(실측: 세션 엔트리 `"details": {}`).
fn empty_details(result: ToolResult) -> ToolResult {
    result.with_details(json!({}))
}

/// 커널 인스턴스마다 기록 폴더 이름을 한 번 정한다(원본 `generation.transcripts`).
type Transcripts = std::sync::Mutex<std::collections::HashMap<String, String>>;

pub struct PythonTool {
    py: Arc<PyBackend>,
    lookup: ToolLookup,
    session_file: Option<PathBuf>,
    transcripts: Transcripts,
}

impl PythonTool {
    pub fn new(py: Arc<PyBackend>, lookup: ToolLookup, session_file: Option<PathBuf>) -> Self {
        Self { py, lookup, session_file, transcripts: Transcripts::default() }
    }

    /// 원본 `appendTranscript`: 실패하면 사유를 돌려준다.
    #[allow(clippy::too_many_arguments)] // 원본 `appendTranscript` 기록 칸 그대로.
    fn append(&self, cwd: &Path, session_id: &str, kernel: Option<&str>, code: &str, output: &str, exit_code: Option<i32>, cancelled: bool, truncated: bool) -> Option<String> {
        let kernel = kernel.map_or_else(crate::eval_js::random_uuid, str::to_string);
        let (dir_stamp, iso) = now_stamps();
        let key = json!([cwd, session_id, kernel]).to_string();
        let dir = self.transcripts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(key).or_insert_with(|| format!("{dir_stamp}-{kernel}")).clone();
        let path = ipykernels_dir(cwd, session_id).join(dir).join("transcript.jsonl");
        let record = json!({"timestamp": iso, "code": code, "output": output, "exitCode": exit_code, "cancelled": cancelled, "truncated": truncated});
        let write = || -> std::io::Result<()> {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path)?;
            f.write_all(format!("{record}\n").as_bytes())
        };
        write().err().map(|e| e.to_string())
    }

    async fn run(&self, args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let Some(scope) = ctx.scope.clone() else { return Ok(empty_details(ToolResult::error(NO_SESSION_ERROR))) };
        let session_id = scope.session_id();
        if session_id.trim().is_empty() {
            return Ok(empty_details(ToolResult::error(NO_SESSION_ERROR)));
        }
        let owner = format!("python:{session_id}");
        if args.get("action").and_then(Value::as_str) == Some("clear") {
            self.py.dispose(&owner).await;
            return Ok(empty_details(ToolResult::text("Python kernel cleared; the next execute starts a fresh kernel.")));
        }
        let Some(code) = args.get("code").and_then(Value::as_str) else {
            return Ok(empty_details(ToolResult::error("Missing required \"code\" parameter for action \"execute\".")));
        };
        let cwd = ctx.cwd.clone();
        let artifacts = ipykernels_dir(&cwd, &session_id).join("artifacts");
        let cell = CellRun {
            code: code.to_string(),
            cwd: cwd.clone(),
            session_key: owner,
            reset: false,
            // 원본은 `python` 도구에 시간 제한을 두지 않는다(취소 신호만).
            timeout: Duration::from_secs(60 * 60 * 24 * 365),
            ctx: ctx.clone(),
            lookup: self.lookup.clone(),
            on_chunk: Arc::new(|_| {}),
        };
        let run = PyRun { cell, artifacts_dir: Some(artifacts.clone()), session_file: self.session_file.clone(), kernel_artifacts_dir: Some(artifacts) };
        let trailer = |output: String, failure: Option<String>| match failure {
            None => output,
            Some(f) if output.is_empty() => format!("[transcript append failed: {f}]"),
            Some(f) => format!("{output}\n[transcript append failed: {f}]"),
        };
        match self.py.execute(run).await {
            Ok(result) => {
                let failure = self.append(&cwd, &session_id, result.kernel_instance_id.as_deref(), code, &result.output, result.exit_code, result.cancelled, result.truncated);
                let output = if result.output.is_empty() { "(no output)".to_string() } else { result.output };
                Ok(empty_details(ToolResult::text(trailer(output, failure))))
            }
            Err(message) => {
                let cancelled = ctx.cancel.is_cancelled();
                let failure = self.append(&cwd, &session_id, None, code, &message, None, cancelled, false);
                Ok(empty_details(ToolResult::error(trailer(message, failure))))
            }
        }
    }
}

impl AgentTool for PythonTool {
    fn name(&self) -> &str {
        "python"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        serde_json::from_str(SCHEMA).unwrap_or(Value::Null)
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }
    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(self.run(args, ctx))
    }
}

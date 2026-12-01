//! 파이썬 백엔드의 실행층(원본 `eval/py/executor.ts`의 `executePython`·`executeOnSession`·`executeWithKernel`, `eval/py/index.ts`).
//! 세션 키마다 커널 하나, 셀은 세션 큐(뮤텍스)에서 차례로 돈다. 다시 설정(reset)하면 커널을 죽이고 새로 띄운다.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::eval_bridge::{BackendResult, CellRun, new_backend_sink};
use crate::eval_py::{ExecOptions, PyKernel};
use crate::eval_py_bridge::{Registration, ensure};
use crate::eval_py_runtime::{check_availability, filter_env, resolve_runtime, skip_check};

struct Session {
    kernel: PyKernel,
    /// 도구 다리 능력 토큰(커널이 바뀌면 새로 만든다).
    capability: String,
}

type Slot = Arc<tokio::sync::Mutex<Option<Session>>>;

/// 한 셀 실행에 더해 파이썬만 아는 입력.
pub struct PyRun {
    pub cell: CellRun,
    /// 산출물 폴더(싱크가 쓴다).
    pub artifacts_dir: Option<PathBuf>,
    /// 커널 환경에 넣는 `PI_SESSION_FILE`·`PI_ARTIFACTS_DIR`(`python` 도구만 준다. eval은 주지 않는다).
    pub session_file: Option<PathBuf>,
    pub kernel_artifacts_dir: Option<PathBuf>,
}

pub struct PyBackend {
    /// 원본 `getPythonEnvDir()`: `~/.gjc/python-env`.
    managed_env: PathBuf,
    sessions: Mutex<HashMap<String, Slot>>,
}

/// 원본 `formatTimeoutAnnotation`. eval은 셀마다 `AbortSignal.timeout`을 넘기므로 시간이 다 되면 커널 안 타이머보다 신호가 먼저 닿아
/// (`throwIfExecutionCancelled`) 이 글이 붙는다(원본 실측: `[Command timed out after 30 seconds]`). 커널이 죽었는지는 따로 알리지 않는다.
fn timeout_annotation(timeout: Duration) -> String {
    let secs = (timeout.as_secs_f64().round() as u64).max(1);
    format!("Command timed out after {secs} seconds")
}

impl PyBackend {
    pub fn new(managed_env: PathBuf) -> Self {
        Self { managed_env, sessions: Mutex::default() }
    }

    /// 원본 `pythonBackend.isAvailable`.
    pub async fn is_available(&self, cwd: &std::path::Path) -> bool {
        skip_check() || check_availability(cwd, &self.managed_env).await.is_ok()
    }

    fn slot(&self, key: &str) -> Slot {
        self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(key.to_string()).or_default().clone()
    }

    /// 세션의 커널을 죽인다(원본 `resetSession`·`disposeKernelSessionsByOwner`).
    pub async fn dispose(&self, key: &str) {
        let slot = self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(key);
        if let Some(slot) = slot
            && let Some(mut session) = slot.lock().await.take()
        {
            session.kernel.shutdown().await;
        }
    }

    pub async fn dispose_all(&self) {
        let keys: Vec<String> = self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).keys().cloned().collect();
        for key in keys {
            self.dispose(&key).await;
        }
    }

    async fn start_kernel(&self, run: &PyRun, key: &str, bridge_url: Option<&str>) -> Result<Session, String> {
        let cell = &run.cell;
        let runtime = if skip_check() {
            resolve_runtime(&cell.cwd, filter_env(std::env::vars()), &self.managed_env)?
        } else {
            check_availability(&cell.cwd, &self.managed_env).await?
        };
        let capability = crate::eval_js::random_uuid();
        let mut extra: BTreeMap<String, String> = BTreeMap::new();
        if let Some(f) = &run.session_file {
            extra.insert("PI_SESSION_FILE".into(), f.to_string_lossy().into_owned());
        }
        if let Some(d) = &run.kernel_artifacts_dir {
            extra.insert("PI_ARTIFACTS_DIR".into(), d.to_string_lossy().into_owned());
        }
        if let Some(url) = bridge_url {
            extra.insert("PI_TOOL_BRIDGE_URL".into(), url.to_string());
            extra.insert("PI_TOOL_BRIDGE_CAPABILITY".into(), capability.clone());
            extra.insert("PI_TOOL_BRIDGE_SESSION".into(), key.to_string());
        }
        let kernel = PyKernel::start(&cell.cwd, &runtime.python_path, &runtime.env, &extra, &cell.ctx.cancel, Some(cell.timeout)).await?;
        Ok(Session { kernel, capability })
    }

    /// 셀 하나를 돌린다. `Err`는 던져진 오류(eval은 도구 오류로, `python` 도구는 `isError` 결과로 낸다).
    pub async fn execute(&self, run: PyRun) -> Result<BackendResult, String> {
        let cell = &run.cell;
        let key = cell.session_key.clone();
        if !skip_check() {
            check_availability(&cell.cwd, &self.managed_env).await?;
        }
        let bridge = ensure().await.ok();
        if cell.reset {
            self.dispose(&key).await;
        }
        let slot = self.slot(&key);
        let mut guard = slot.lock().await;
        if guard.as_ref().is_none_or(|s| !s.kernel.is_alive()) {
            if let Some(mut old) = guard.take() {
                old.kernel.shutdown().await;
            }
            *guard = Some(self.start_kernel(&run, &key, bridge.map(|b| b.url.as_str())).await?);
        }
        let session = guard.as_mut().ok_or("Python kernel is not running")?;
        let instance_id = session.kernel.instance_id.clone();
        let mut sink = new_backend_sink(run.artifacts_dir.clone());
        let hook = cell.on_chunk.clone();
        sink.set_raw_hook(Box::new(move |chunk| hook(chunk)));
        let displays: Arc<Mutex<Vec<Value>>> = Arc::default();
        let _registration = match bridge {
            Some(b) => {
                let shared = displays.clone();
                let emit: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |event| shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(serde_json::json!({"type": "status", "event": event})));
                let reg = Registration { session_id: key.clone(), lookup: cell.lookup.clone(), ctx: cell.ctx.clone(), emit_status: emit };
                Some(b.register(&session.capability, reg)?)
            }
            None => None,
        };
        let mut outputs = Vec::<Value>::new();
        let result = session
            .kernel
            .execute(&cell.code, ExecOptions { cancel: &cell.ctx.cancel, timeout: Some(cell.timeout), silent: false, on_chunk: &mut |t| sink.push(t.as_bytes()), on_display: &mut |o| outputs.push(o) })
            .await;
        let mut display = std::mem::take(&mut *displays.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        display.extend(outputs);
        if result.cancelled {
            let notice = result.timed_out.then(|| timeout_annotation(cell.timeout));
            let mut r = BackendResult::from_summary(sink.dump(notice.as_deref()), None, true, display);
            r.kernel_instance_id = Some(instance_id);
            return Ok(r);
        }
        let code = if result.status_ok { 0 } else { 1 };
        let mut r = BackendResult::from_summary(sink.dump(None), Some(code), false, display);
        r.kernel_instance_id = Some(instance_id);
        Ok(r)
    }
}

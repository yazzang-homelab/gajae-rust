//! eval의 도구 다리: 셀 안의 `tool.<이름>(인자)`가 세션 도구를 부른다(원본 `eval/js/tool-bridge.ts`의 `callSessionTool`, 파이썬 쪽 `eval/py/tool-bridge.ts`가 같은 함수를 쓴다).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gjc_core::{AgentTool, Cancel, ToolContext, UserContentBlock};
use serde_json::{Map, Value, json};

/// 원본 `tools/eval.ts` (#6237): eval 안에서 `tool.eval(...)` 재진입 시 돌려주는 오류 문구.
pub const NESTED_EVAL_ERROR: &str = "eval cannot be called from inside eval; add another cell to this eval call instead.";

/// 원본 `NestedToolScope` (`tools/index.ts`, #6237/#7327):
/// 모델의 eval 호출 하나당 만들어져 셀 안의 중첩 `tool.<name>()` 호출에 귀속·중단 범위를 전달한다.
#[derive(Debug)]
pub struct NestedToolScope {
    /// 이 범위를 연 모델의 eval `tool_call_id`.
    pub parent_tool_call_id: String,
    /// 부모 eval이 취소되거나 끝나면 함께 취소되는 중첩 작업용 토큰.
    pub cancel: Cancel,
    closed: AtomicBool,
    invalidated_by: Mutex<Vec<String>>,
}

impl NestedToolScope {
    pub fn new(parent_tool_call_id: impl Into<String>, parent_cancel: &Cancel) -> Arc<Self> {
        Arc::new(Self {
            parent_tool_call_id: parent_tool_call_id.into(),
            cancel: parent_cancel.child_token(),
            closed: AtomicBool::new(false),
            invalidated_by: Mutex::new(Vec::new()),
        })
    }

    /// eval 호출이 끝나면 범위를 닫고 남아 있는 중첩 호출을 모두 취소한다.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cancel.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.is_closed() || self.cancel.is_cancelled()
    }

    pub fn record_invalidated(&self, rules: impl IntoIterator<Item = String>) {
        let mut guard = self.invalidated_by.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.extend(rules);
    }

    pub fn invalidated_by(&self) -> Vec<String> {
        self.invalidated_by.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

/// 이름으로 세션 도구를 찾는 함수(원본 `session.getToolForExecution ?? getToolByName`). 도구 조립이 끝난 뒤 채워진다.
pub type ToolLookup = Arc<dyn Fn(&str) -> Option<Arc<dyn AgentTool>> + Send + Sync>;

/// 원본 `getToolForExecution(name, { nestedToolScope })`: eval 안 중첩 호출에 범위를 넘기는 선택적 조회기.
pub type ScopedToolLookup = Arc<dyn Fn(&str, Option<Arc<NestedToolScope>>) -> Option<Arc<dyn AgentTool>> + Send + Sync>;

/// 다리 호출의 실패. 원본은 던져진 `Error`를 `{name, message, stack, isDesigned, …}`로 실어 보낸다.
#[derive(Debug, Clone)]
pub struct BridgeFailure {
    pub message: String,
}

fn has_error(is_error: bool, details: Option<&Value>) -> bool {
    is_error || details.and_then(|d| d.get("isError")).and_then(Value::as_bool) == Some(true)
}

/// 원본 `normalizeArgs`: 객체 인자에 `_i`가 없으면 `"js prelude"`를 넣는다(배열·원시값은 그대로).
fn normalize_args(args: Value) -> Value {
    match args {
        Value::Object(mut map) => {
            if !map.contains_key("_i") {
                map.insert("_i".into(), Value::String("js prelude".into()));
            }
            Value::Object(map)
        }
        other => other,
    }
}

/// JS의 `text.slice(0, n)`(UTF-16 단위).
fn slice_utf16(text: &str, n: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(units.get(..n.min(units.len())).unwrap_or(&[]))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// 원본 `summarizeToolResult`.
fn summarize(name: &str, args: &Value, details: Option<&Value>, text: &str, has_err: bool) -> Value {
    let get = |k: &str| args.get(k).cloned().unwrap_or(Value::Null);
    let detail = |k: &str| details.and_then(|d| d.get(k)).cloned().unwrap_or(Value::Null);
    let mut event = Map::new();
    let mut put = |k: &str, v: Value| {
        // JS는 `undefined` 값을 JSON으로 보낼 때 빼 버린다.
        if !v.is_null() {
            event.insert(k.into(), v);
        }
    };
    match name {
        "read" => {
            put("op", json!("read"));
            put("path", get("path"));
            put("chars", json!(utf16_len(text)));
            put("preview", json!(slice_utf16(text, 500)));
        }
        "write" => {
            put("op", json!("write"));
            put("path", get("path"));
            put("chars", json!(args.get("content").and_then(Value::as_str).map_or(0, utf16_len)));
        }
        "grep" => {
            put("op", json!("grep"));
            put("pattern", get("pattern"));
            put("path", get("path"));
            put("count", detail("matchCount"));
        }
        "find" => {
            put("op", json!("find"));
            put("pattern", get("pattern"));
            put("count", detail("fileCount"));
            if let Some(files) = details.and_then(|d| d.get("files")).and_then(Value::as_array) {
                put("matches", Value::Array(files.iter().take(20).cloned().collect()));
            }
        }
        "bash" => {
            put("op", json!("run"));
            put("cmd", get("command"));
            if let Some(code) = details.and_then(|d| d.get("exitCode")).filter(|c| c.is_number()) {
                put("code", code.clone());
            }
            put("output", json!(slice_utf16(text, 500)));
        }
        _ => {
            put("op", json!(name));
            put("chars", json!(utf16_len(text)));
        }
    }
    if has_err {
        event.insert("hasError".into(), Value::Bool(true));
        event.insert("error".into(), json!(slice_utf16(text, 500)));
    }
    Value::Object(event)
}

/// 원본 `callSessionTool`. `emit_status`는 요약 이벤트를 받는다. 값은 문자열(세부·이미지·오류가 없을 때) 또는 `{text, details, images?, hasError?}`.
pub async fn call_session_tool(lookup: &ToolLookup, name: &str, args: Value, ctx: &ToolContext, emit_status: &(dyn Fn(Value) + Send + Sync)) -> Result<Value, BridgeFailure> {
    if name == "eval" {
        emit_status(json!({"op": name, "error": NESTED_EVAL_ERROR}));
        return Err(BridgeFailure { message: NESTED_EVAL_ERROR.to_string() });
    }
    if ctx.cancel.is_cancelled() {
        emit_status(json!({"op": name, "error": "Operation aborted"}));
        return Err(BridgeFailure { message: "Operation aborted".to_string() });
    }
    let Some(tool) = lookup(name) else {
        return Err(BridgeFailure { message: format!("Unknown tool from js runtime: {name}") });
    };
    if ctx.cancel.is_cancelled() {
        emit_status(json!({"op": name, "error": "Operation aborted"}));
        return Err(BridgeFailure { message: "Operation aborted".to_string() });
    }
    let args = normalize_args(args);
    let call_id = format!("js-{name}-{}", uuid_like());
    let mut inner = ctx.clone();
    inner.on_update = None;
    match tool.execute(&call_id, args.clone(), inner).await {
        Ok(result) => {
            let text: String = result.content.iter().filter_map(|c| if let UserContentBlock::Text(t) = c { Some(t.text.as_str()) } else { None }).collect();
            let images: Vec<Value> = result
                .content
                .iter()
                .filter_map(|c| if let UserContentBlock::Image(i) = c { Some(json!({"mimeType": i.mime_type, "data": i.data})) } else { None })
                .collect();
            let err = has_error(result.is_error, result.details.as_ref());
            emit_status(summarize(name, &args, result.details.as_ref(), &text, err));
            if result.details.is_none() && images.is_empty() && !err {
                return Ok(Value::String(text));
            }
            let mut value = Map::new();
            value.insert("text".into(), Value::String(text));
            if let Some(d) = result.details {
                value.insert("details".into(), d);
            }
            if !images.is_empty() {
                value.insert("images".into(), Value::Array(images));
            }
            if err {
                value.insert("hasError".into(), Value::Bool(true));
            }
            Ok(Value::Object(value))
        }
        Err(error) => {
            emit_status(json!({"op": name, "error": error.0}));
            Err(BridgeFailure { message: error.0 })
        }
    }
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{:x}-{:x}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// 셀 하나를 돌리는 입력(원본 `ExecutorBackendExecOptions`).
pub struct CellRun {
    pub code: String,
    pub cwd: std::path::PathBuf,
    pub session_key: String,
    pub reset: bool,
    /// 셀 마감까지 남은 시간(원본 `deadlineMs - now`).
    pub timeout: std::time::Duration,
    pub ctx: ToolContext,
    pub lookup: ToolLookup,
    /// 백엔드 싱크가 걸러낸 조각마다 부르는 함수(원본 `onChunk`: 바깥 싱크·진행 갱신으로 간다).
    pub on_chunk: Arc<dyn Fn(&str) + Send + Sync>,
}

/// 백엔드가 돌려주는 한 셀의 결과(원본 `ExecutorBackendResult`).
#[derive(Debug, Clone, Default)]
pub struct BackendResult {
    pub output: String,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
    pub artifact_id: Option<String>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// `{type: "json", data}`·`{type: "image", data, mimeType}`·`{type: "markdown"}`·`{type: "status", event}`.
    pub display_outputs: Vec<Value>,
    /// 셀을 돌린 파이썬 커널의 인스턴스 id(원본 `onKernelStart`; `python` 도구가 기록 폴더 이름에 쓴다).
    pub kernel_instance_id: Option<String>,
}

/// 원본 설정 `tools.artifactHeadBytes` 기본값(`resolveOutputSinkHeadBytes`)과 `resolveOutputMaxColumns` 기본값.
pub const EVAL_HEAD_BYTES: usize = 20 * 1024;
pub const EVAL_MAX_COLUMNS: usize = 768;
/// 원본 `DEFAULT_MAX_BYTES`: eval 백엔드 싱크의 꼬리 창.
pub const EVAL_TAIL_BYTES: usize = 50 * 1024;

impl BackendResult {
    pub fn from_summary(summary: crate::sink::OutputSummary, exit_code: Option<i32>, cancelled: bool, display_outputs: Vec<Value>) -> Self {
        Self {
            output: summary.output,
            exit_code,
            cancelled,
            truncated: summary.truncated,
            artifact_id: summary.artifact_id,
            total_lines: summary.total_lines,
            total_bytes: summary.total_bytes,
            output_lines: summary.output_lines,
            output_bytes: summary.output_bytes,
            display_outputs,
            kernel_instance_id: None,
        }
    }
}

/// 백엔드 싱크를 만든다(원본 `new OutputSink({spillThreshold: DEFAULT_MAX_BYTES, headBytes, maxColumns, artifact…})`).
pub fn new_backend_sink(artifacts_dir: Option<std::path::PathBuf>) -> crate::sink::OutputSink {
    crate::sink::OutputSink::new(EVAL_TAIL_BYTES, EVAL_MAX_COLUMNS, artifacts_dir, "eval").with_head_bytes(EVAL_HEAD_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use gjc_core::{ToolError, ToolResult};

    struct DummyTool(&'static str);

    impl AgentTool for DummyTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn execute<'a>(&'a self, _id: &'a str, _args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
            Box::pin(async { Ok(ToolResult::text("ok")) })
        }
    }

    #[tokio::test]
    async fn nested_eval_call_is_rejected_with_exact_error() {
        let lookup: ToolLookup = Arc::new(|name| Some(Arc::new(DummyTool(if name == "eval" { "eval" } else { "other" }))));
        let d = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(d.path());
        let events = Mutex::new(Vec::new());
        let err = call_session_tool(&lookup, "eval", json!({"cells": []}), &ctx, &|e| events.lock().unwrap().push(e)).await.unwrap_err();
        assert_eq!(err.message, NESTED_EVAL_ERROR);
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn nested_tool_scope_aborts_on_parent_cancel_and_on_close() {
        let parent = Cancel::new();
        let scope = NestedToolScope::new("call-1", &parent);
        assert_eq!(scope.parent_tool_call_id, "call-1");
        assert!(!scope.is_closed() && !scope.is_cancelled());

        let d = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.cancel = scope.cancel.clone();
        let lookup: ToolLookup = Arc::new(|_| Some(Arc::new(DummyTool("read"))));

        // 살아 있는 범위에서는 호출이 성공한다.
        let ok = call_session_tool(&lookup, "read", json!({}), &ctx, &|_| {}).await.unwrap();
        assert_eq!(ok, json!("ok"));

        // 범위가 닫히면 늦은 중첩 호출은 즉시 중단된다.
        scope.close();
        assert!(scope.is_closed() && scope.is_cancelled());
        let err = call_session_tool(&lookup, "read", json!({}), &ctx, &|_| {}).await.unwrap_err();
        assert_eq!(err.message, "Operation aborted");

        // 부모 취소가 중첩 범위로 전파된다.
        let parent2 = Cancel::new();
        let scope2 = NestedToolScope::new("call-2", &parent2);
        parent2.cancel();
        assert!(scope2.is_cancelled());
    }
}

//! `eval` 도구: 한 호출에 셀 여러 개를 파이썬·JS 백엔드로 차례로 돌린다(원본 `tools/eval.ts`, `tools/eval-backends.ts`).
//! 셀의 상태는 언어별로 세션과 호출을 넘어 남는다. 백엔드는 [`crate::eval_js`](bun 보조 프로세스)와 [`crate::eval_py`](러너 하위 프로세스).
//!
//! # 미구현
//! - 세션 해체(`trackEvalExecution`·`assertEvalExecutionAllowed`).
//! - TUI 렌더러(`evalToolRenderer`)와 진행 갱신의 `TailBuffer` 세부(갱신은 꼬리 글만 싣는다).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult, UserContentBlock};
use serde_json::{Map, Value, json};

use crate::eval_bridge::{BackendResult, CellRun, EVAL_HEAD_BYTES, EVAL_MAX_COLUMNS, EVAL_TAIL_BYTES, NestedToolScope, ScopedToolLookup, ToolLookup};
use crate::eval_js::JsBackend;
use crate::eval_py_exec::{PyBackend, PyRun};
use crate::meta::ResultBuilder;
use crate::sink::{OutputSink, OutputSummary};

const SCHEMA: &str = include_str!("../prompts/eval.schema.json");
const DESC_BOTH: &str = include_str!("../prompts/eval_both.md");
const DESC_PY: &str = include_str!("../prompts/eval_py.md");
const DESC_JS: &str = include_str!("../prompts/eval_js.md");
/// 원본 `MAX_DISPLAY_TEXT_BYTES`.
const MAX_DISPLAY_TEXT: usize = 8000;

/// 설정 `eval.py`·`eval.js`(기본 켜짐)와 환경 변수로 정해지는 백엔드 허용(원본 `resolveEvalBackends`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backends {
    pub py: bool,
    pub js: bool,
}

fn truthy(v: Option<&str>) -> bool {
    crate::eval_py_runtime::is_truthy_flag(v)
}

/// 원본 `resolveEvalBackendsFromEnv`: `GJC_PY` 토큰이 이기고, 없으면 옛 `PI_PY`·`PI_JS` 플래그.
pub fn backends_from_env(get: &dyn Fn(&str) -> Option<String>) -> Option<Backends> {
    if let Some(raw) = get("GJC_PY") {
        match raw.trim().to_lowercase().as_str() {
            "0" | "bash" | "js" => return Some(Backends { py: false, js: true }),
            "1" | "py" => return Some(Backends { py: true, js: false }),
            "mix" | "both" => return Some(Backends { py: true, js: true }),
            _ => {}
        }
    }
    let (py, js) = (get("PI_PY"), get("PI_JS"));
    if py.is_none() && js.is_none() {
        return None;
    }
    Some(Backends { py: py.is_none_or(|v| truthy(Some(&v))), js: js.is_none_or(|v| truthy(Some(&v))) })
}

pub fn resolve_backends(settings: Backends) -> Backends {
    backends_from_env(&|k| std::env::var(k).ok()).unwrap_or(settings)
}

/// 도구 설명: 허용된 백엔드에 맞춰 렌더한 세 가지 중 하나(원본 `getEvalToolDescription`).
pub fn description_for(b: Backends) -> &'static str {
    match (b.py, b.js) {
        (true, false) => DESC_PY,
        (false, true) => DESC_JS,
        _ => DESC_BOTH,
    }
}

pub struct EvalTool {
    lookup: ToolLookup,
    scoped_lookup: Option<ScopedToolLookup>,
    js: Arc<JsBackend>,
    py: Arc<PyBackend>,
    settings: Backends,
    session_file: Option<PathBuf>,
    description: &'static str,
}

impl EvalTool {
    pub fn new(lookup: ToolLookup, js: Arc<JsBackend>, py: Arc<PyBackend>, settings: Backends, session_file: Option<PathBuf>) -> Self {
        let description = description_for(resolve_backends(settings));
        Self { lookup, scoped_lookup: None, js, py, settings, session_file, description }
    }

    /// 원본 `getToolForExecution(name, { nestedToolScope })` 경로를 연결한다(선택).
    pub fn with_scoped_lookup(mut self, scoped_lookup: ScopedToolLookup) -> Self {
        self.scoped_lookup = Some(scoped_lookup);
        self
    }
}

fn json_scalar(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// 원본 `formatDisplayJsonForText`: `JSON.stringify(value, null, 2)`를 8000자로 자른다.
fn display_json_text(value: &Value) -> String {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| json_scalar(value));
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > MAX_DISPLAY_TEXT {
        let head = String::from_utf16_lossy(units.get(..MAX_DISPLAY_TEXT).unwrap_or(&[]));
        return format!("{head}\n… ({} chars truncated)", units.len() - MAX_DISPLAY_TEXT);
    }
    text
}

/// 원본 `formatDisplayOutputsForText`.
fn display_outputs_text(outputs: &[Value]) -> String {
    let mut chunks = Vec::new();
    for output in outputs.iter().filter(|o| o["type"] == "json") {
        chunks.push(format!("display[{}]:\n{}", chunks.len() + 1, display_json_text(&output["data"])));
    }
    chunks.join("\n\n")
}

/// JS의 `String.prototype.trim`(공백·개행·BOM 등 유니코드 공백).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// 원본 `summarizeFinal`.
fn summarize_final(combined: &str, raw: &OutputSummary) -> OutputSummary {
    let output_lines = if combined.is_empty() { 0 } else { combined.split('\n').count() };
    let output_bytes = combined.len();
    let missing_lines = raw.total_lines.saturating_sub(raw.output_lines);
    let missing_bytes = raw.total_bytes.saturating_sub(raw.output_bytes);
    OutputSummary {
        output: combined.to_string(),
        truncated: raw.truncated,
        total_lines: output_lines + missing_lines,
        total_bytes: output_bytes + missing_bytes,
        output_lines,
        output_bytes,
        artifact_id: raw.artifact_id.clone(),
        ..Default::default()
    }
}

impl AgentTool for EvalTool {
    fn name(&self) -> &str {
        "eval"
    }
    fn description(&self) -> &str {
        self.description
    }
    fn parameters(&self) -> Value {
        serde_json::from_str(SCHEMA).unwrap_or(Value::Null)
    }
    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }
    /// 원본 `intent`.
    fn intent(&self, args: &Value) -> Option<String> {
        let cells = args.get("cells").and_then(Value::as_array).cloned().unwrap_or_default();
        let Some(first) = cells.iter().find(|c| c.is_object()) else { return Some("evaluating".into()) };
        let title = first.get("title").and_then(Value::as_str).filter(|t| !t.is_empty());
        let language = first.get("language").and_then(Value::as_str).unwrap_or("?");
        let label = title.map_or_else(|| format!("running {language}"), str::to_string);
        Some(if cells.len() > 1 { format!("{label} (+{})", cells.len() - 1) } else { label })
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(self.run(tool_call_id.to_string(), args, ctx))
    }
}

/// 해석이 끝난 셀(원본 `ResolvedEvalCell`).
struct Cell {
    title: Option<String>,
    code: String,
    timeout: Duration,
    reset: bool,
    python: bool,
}

impl Cell {
    fn id(&self) -> &'static str {
        if self.python { "python" } else { "js" }
    }
}

/// 진행 갱신이 싣는 꼬리 글의 상한(원본 `TailBuffer(DEFAULT_MAX_BYTES * 2)`).
const TAIL_CAP: usize = EVAL_TAIL_BYTES * 2;

fn tool_error(message: &str) -> ToolError {
    ToolError::new(message)
}

impl EvalTool {
    /// 원본 `resolveBackend`.
    async fn resolve(&self, python: bool, cwd: &std::path::Path) -> Result<(), ToolError> {
        let allowed = resolve_backends(self.settings);
        if python {
            if !allowed.py {
                return Err(tool_error("Python backend is disabled (eval.py = false)."));
            }
            if !self.py.is_available(cwd).await {
                return Err(tool_error("Python backend is unavailable in this session. Pass language: \"js\" or install the python kernel."));
            }
            return Ok(());
        }
        if !allowed.js {
            return Err(tool_error("JavaScript backend is disabled (eval.js = false)."));
        }
        Ok(())
    }

    async fn run(&self, tool_call_id: String, args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        // 원본 `bashRestrictionBlocksEval`(eval.ts:147): bash 허용 목록·read-only 프로필이 켜진 세션은 셀 하나도 돌리기 전에 거절한다.
        if ctx.scope.as_ref().is_some_and(|s| {
            let r = s.bash_restriction();
            crate::bash_allowed_prefixes::restriction_blocks_eval(r.profile, &r.prefixes)
        }) {
            return Err(tool_error("Eval is unavailable while this session's bash allowlist or read-only profile is active."));
        }
        // 원본 #6237/#7327: 이 eval 호출에 묶인 중첩 도구 범위. eval이 끝나거나 취소되면 중첩 호출도 함께 중단된다.
        let nested_scope = NestedToolScope::new(tool_call_id, &ctx.cancel);
        struct ScopeDropGuard(Arc<NestedToolScope>);
        impl Drop for ScopeDropGuard {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        let _scope_guard = ScopeDropGuard(Arc::clone(&nested_scope));
        let cell_lookup: ToolLookup = {
            let base = self.lookup.clone();
            let scoped = self.scoped_lookup.clone();
            let scope = Arc::clone(&nested_scope);
            Arc::new(move |name: &str| {
                if name == "eval" || scope.is_closed() {
                    return None;
                }
                if let Some(ref s) = scoped {
                    s(name, Some(Arc::clone(&scope)))
                } else {
                    base(name)
                }
            })
        };
        let mut cell_ctx = ctx.clone();
        cell_ctx.cancel = nested_scope.cancel.clone();
        let cwd = ctx.cwd.clone();
        let session_key = match &self.session_file {
            Some(f) => format!("session:{}:cwd:{}", f.display(), cwd.display()),
            None => format!("cwd:{}", cwd.display()),
        };
        // 원본 `createTools`: JS가 꺼져 있고 파이썬만 허용인데 파이썬을 못 쓰면 eval 도구 자체가 없다.
        let allowed = resolve_backends(self.settings);
        if allowed.py && !allowed.js && !self.py.is_available(&cwd).await {
            return Err(tool_error("Tool \"eval\" failed to load"));
        }
        let mut cells = Vec::new();
        for cell in args.get("cells").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            let python = cell.get("language").and_then(Value::as_str) == Some("py");
            self.resolve(python, &cwd).await?;
            // 원본 `clampTimeout("eval", timeout)`: 기본 30초, 1~600초.
            let secs = cell.get("timeout").and_then(Value::as_f64).unwrap_or(30.0).clamp(1.0, 600.0);
            cells.push(Cell {
                title: cell.get("title").and_then(Value::as_str).map(str::to_string),
                code: cell.get("code").and_then(Value::as_str).unwrap_or("").to_string(),
                timeout: Duration::from_secs_f64(secs),
                reset: cell.get("reset").and_then(Value::as_bool).unwrap_or(false),
                python,
            });
        }
        let mut languages: Vec<&str> = Vec::new();
        for c in &cells {
            if !languages.contains(&c.id()) {
                languages.push(c.id());
            }
        }
        // 원본 `allocateOutputArtifact("eval")`: 호출마다 번호 하나를 쓴다(실측: 첫 호출의 안전망 산출물이 `1.eval.log`). 그 경로는 쓰이지 않아
        // 바깥 싱크에 산출물이 없다. 그래서 싱크가 가려낸 글이 결과 본문이 되고 결과 크기 안전망이 그 본문을 저장한다.
        if let Some(dir) = &ctx.artifacts_dir {
            let _ = crate::artifact::reserve(dir);
        }
        let mut sink = OutputSink::new(EVAL_TAIL_BYTES, EVAL_MAX_COLUMNS, None, "eval").with_head_bytes(EVAL_HEAD_BYTES);
        let tail = Arc::new(std::sync::Mutex::new(String::new()));
        let chunk_queue: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut results: Vec<Map<String, Value>> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut m = Map::new();
                m.insert("index".into(), json!(i));
                if let Some(t) = &c.title {
                    m.insert("title".into(), json!(t));
                }
                m.insert("code".into(), json!(c.code));
                m.insert("language".into(), json!(c.id()));
                m.insert("output".into(), json!(""));
                m.insert("status".into(), json!("pending"));
                m
            })
            .collect();
        let mut json_outputs: Vec<Value> = Vec::new();
        let mut images: Vec<UserContentBlock> = Vec::new();
        let mut image_count = 0usize;
        let mut status_events: Vec<Value> = Vec::new();
        let mut cell_outputs: Vec<String> = Vec::new();

        for (i, cell) in cells.iter().enumerate() {
            if let Some(r) = results.get_mut(i) {
                r.insert("status".into(), json!("running"));
                r.insert("output".into(), json!(""));
            }
            let queue = chunk_queue.clone();
            let run = CellRun {
                code: cell.code.clone(),
                cwd: cwd.clone(),
                session_key: if cell.python { format!("python:{session_key}") } else { session_key.clone() },
                reset: cell.reset,
                timeout: cell.timeout,
                ctx: cell_ctx.clone(),
                lookup: cell_lookup.clone(),
                on_chunk: Arc::new(move |chunk| queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(chunk.to_string())),
            };
            let started = std::time::Instant::now();
            let result: BackendResult = if cell.python {
                let pr = PyRun { cell: run, artifacts_dir: None, session_file: None, kernel_artifacts_dir: None };
                self.py.execute(pr).await.map_err(ToolError::new)?
            } else {
                self.js.execute(run, None).await
            };
            let duration_ms = started.elapsed().as_millis() as u64;
            for chunk in chunk_queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain(..) {
                sink.push(chunk.as_bytes());
                let mut t = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                t.push_str(&chunk);
                if t.len() > TAIL_CAP {
                    let cut = (t.len() - TAIL_CAP..t.len()).find(|k| t.is_char_boundary(*k)).unwrap_or(t.len());
                    *t = t.get(cut..).unwrap_or("").to_string();
                }
            }
            let mut cell_status: Vec<Value> = Vec::new();
            let mut cell_displays: Vec<Value> = Vec::new();
            let mut has_markdown = false;
            for output in &result.display_outputs {
                match output["type"].as_str().unwrap_or("") {
                    "json" => {
                        json_outputs.push(output["data"].clone());
                        cell_displays.push(output.clone());
                    }
                    "image" => {
                        image_count += 1;
                        images.push(UserContentBlock::Image(gjc_core::ImageContent { data: output["data"].as_str().unwrap_or("").to_string(), mime_type: output["mimeType"].as_str().unwrap_or("").to_string() }));
                        cell_displays.push(output.clone());
                    }
                    "status" => {
                        status_events.push(output["event"].clone());
                        cell_status.push(output["event"].clone());
                    }
                    "markdown" => has_markdown = true,
                    _ => {}
                }
            }
            let stdout = js_trim(&result.output);
            let display_text = display_outputs_text(&cell_displays);
            let cell_output = if !stdout.is_empty() && !display_text.is_empty() { format!("{stdout}\n\n{display_text}") } else if !stdout.is_empty() { stdout.to_string() } else { display_text };
            if let Some(r) = results.get_mut(i) {
                r.insert("output".into(), json!(cell_output));
                if !cell_status.is_empty() {
                    r.insert("statusEvents".into(), Value::Array(cell_status));
                }
                if let Some(code) = result.exit_code {
                    r.insert("exitCode".into(), json!(code));
                }
                r.insert("durationMs".into(), json!(duration_ms));
                if has_markdown {
                    r.insert("hasMarkdown".into(), json!(true));
                }
            }
            let mut combined_cell = String::new();
            if cells.len() > 1 {
                let header = format!("[{}/{}]", i + 1, cells.len());
                let title = cell.title.as_deref().filter(|t| !t.is_empty()).map(|t| format!(" {t}")).unwrap_or_default();
                combined_cell = if cell_output.is_empty() { format!("{header}{title} (ok)") } else { format!("{header}{title}\n{cell_output}") };
                cell_outputs.push(combined_cell.clone());
            } else if !cell_output.is_empty() {
                combined_cell = cell_output.clone();
                cell_outputs.push(combined_cell.clone());
            }
            if !combined_cell.is_empty() {
                let prefix = if cell_outputs.len() > 1 { "\n\n" } else { "" };
                let mut t = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                t.push_str(&format!("{prefix}{combined_cell}"));
            }
            let failed = result.cancelled || result.exit_code.is_some_and(|c| c != 0);
            if let Some(r) = results.get_mut(i) {
                r.insert("status".into(), json!(if failed { "error" } else { "complete" }));
            }
            if let Some(cb) = &ctx.on_update {
                let text = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                cb(ToolResult::text(text).with_details(self.details(&languages, &results, &json_outputs, &status_events, false)));
            }
            if failed {
                let combined = cell_outputs.join("\n\n");
                let text = if result.cancelled {
                    let message = if result.output.is_empty() { "Command aborted".to_string() } else { result.output.clone() };
                    if cells.len() > 1 { format!("{combined}\n\nCell {} aborted: {message}", i + 1) } else if combined.is_empty() { message } else { combined.clone() }
                } else {
                    let code = result.exit_code.unwrap_or(1);
                    if cells.len() > 1 {
                        format!("{combined}\n\nCell {} failed (exit code {code}). Earlier cells succeeded—their state persists. Fix only cell {}.", i + 1, i + 1)
                    } else if combined.is_empty() {
                        format!("Command exited with code {code}")
                    } else {
                        format!("{combined}\n\nCommand exited with code {code}")
                    }
                };
                return Ok(self.finish(text, images, &combined, sink, &languages, &results, &json_outputs, &status_events, true));
            }
        }
        let combined = cell_outputs.join("\n\n");
        let text = if !combined.is_empty() {
            combined.clone()
        } else if image_count > 0 {
            format!("(displayed {image_count} image{}; no text output)", if image_count == 1 { "" } else { "s" })
        } else {
            "(no output)".to_string()
        };
        Ok(self.finish(text, images, &combined, sink, &languages, &results, &json_outputs, &status_events, false))
    }

    /// 상세 객체(원본 `EvalToolDetails`).
    fn details(&self, languages: &[&str], cells: &[Map<String, Value>], json_outputs: &[Value], status_events: &[Value], is_error: bool) -> Value {
        let mut d = Map::new();
        d.insert("language".into(), json!(languages.first()));
        d.insert("languages".into(), json!(languages));
        d.insert("cells".into(), Value::Array(cells.iter().cloned().map(Value::Object).collect()));
        if !json_outputs.is_empty() {
            d.insert("jsonOutputs".into(), Value::Array(json_outputs.to_vec()));
        }
        if !status_events.is_empty() {
            d.insert("statusEvents".into(), Value::Array(status_events.to_vec()));
        }
        if is_error {
            d.insert("isError".into(), json!(true));
        }
        Value::Object(d)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(&self, text: String, images: Vec<UserContentBlock>, combined: &str, sink: OutputSink, languages: &[&str], cells: &[Map<String, Value>], json_outputs: &[Value], status_events: &[Value], is_error: bool) -> ToolResult {
        let summary = summarize_final(combined, &sink.dump(None));
        let details = match self.details(languages, cells, json_outputs, status_events, is_error) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let mut content = vec![UserContentBlock::text(text)];
        content.extend(images);
        ResultBuilder::new(details).content(content).truncation_from_summary(&summary, false).done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
    }

    #[test]
    fn gjc_py_토큰이_옛_플래그보다_먼저다() {
        assert_eq!(backends_from_env(&env(&[("GJC_PY", "js"), ("PI_JS", "0")])), Some(Backends { py: false, js: true }));
        assert_eq!(backends_from_env(&env(&[("GJC_PY", "py")])), Some(Backends { py: true, js: false }));
        assert_eq!(backends_from_env(&env(&[("GJC_PY", "mix")])), Some(Backends { py: true, js: true }));
        assert_eq!(backends_from_env(&env(&[("PI_PY", "0")])), Some(Backends { py: false, js: true }));
        assert_eq!(backends_from_env(&env(&[])), None);
    }

    #[test]
    fn 설명은_허용된_백엔드로_고른다() {
        assert_eq!(description_for(Backends { py: true, js: false }), DESC_PY);
        assert_eq!(description_for(Backends { py: false, js: true }), DESC_JS);
        assert_eq!(description_for(Backends { py: true, js: true }), DESC_BOTH);
    }

    #[test]
    fn 요약은_바깥_싱크가_못_보인_분량을_합친다() {
        let raw = OutputSummary { total_lines: 100, total_bytes: 5000, output_lines: 40, output_bytes: 2000, truncated: true, ..Default::default() };
        let s = summarize_final("a\nb", &raw);
        assert_eq!((s.output_lines, s.output_bytes, s.total_lines, s.total_bytes), (2, 3, 62, 3003));
    }

    #[test]
    fn eval_설명에_배치_도구_호출_안내가_포함된다() {
        for desc in [DESC_BOTH, DESC_JS, DESC_PY] {
            assert!(desc.contains("**Batching tool calls through eval:**"), "{desc}");
            assert!(desc.contains("`eval` itself cannot be called from inside a cell"), "{desc}");
        }
    }
}

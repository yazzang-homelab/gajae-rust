//! 내장 도구(read, bash, edit, write, find, search, todo_write, search_tool_bm25, move_session) 구현. 기본 활성 목록에서 `todo_write`는 빠진다.
//! `search_tool_bm25`·`move_session`은 세션 상태가 필요해 [`ToolDiscovery`]·[`SessionRescope`]를 받아 만든다(`builtin_tools`에는 없다).
//!
//! # 미구현
//! - 원본의 내장 brush 셸(시스템 `bash -c`/`sh -c`만 사용),
//!   bash 출력 minimizer 필터와 `async` 백그라운드 실행.
//! - read: 문서 변환(pdf/docx/pptx/xlsx/rtf/epub/ipynb), SQLite·아카이브·URL·내부 URI(`agent://` 등) 읽기,
//!   `:conflicts` 선택자, 충돌 마커 경고. (표시 모드는 `edit_mode`가 `readLineNumbers`로 정한다.)
//! - edit: vim 모드(해석만 되고 실행은 오류), 스트리밍 미리보기, TUI 렌더, LSP 진단·포맷터 연동,
//!   노트북 편집, 자동 생성 파일, 읽기 스냅샷 캐시 기반 오래된 앵커 복구, 경로 단위 프로세스 간 잠금(patch·apply_patch).
//! - 모든 도구의 `_i` 인자는 스키마에만 있고 실행 때 무시한다.
//! - find/search: 내부 URL·아카이브 멤버 경로, 라운드 로빈 인터리브, untrusted 콘텐츠 펜스 래핑.
//! - LSP, 브라우저. (task/subagent/irc/yield는 `gjc-cli/src/subagent`, 읽기의 agent 주소는 `read.rs`의 `read_agent`가 맡는다.)

pub mod artifact;
pub mod ast_edit;
pub mod ast_grep;
mod ast_scope;
pub mod bash;
pub mod bash_allowed_prefixes;
pub mod shell_chain;
pub mod shell_client;
pub mod shell_env;
pub mod shell_worker;
pub mod bisect;
pub mod composer_bash_policy;
pub mod bridge;
pub mod edit;
pub mod cron;
pub mod dap_client;
pub mod dap_config;
pub mod dap_session;
pub mod debug;
pub mod debug_report;
pub mod edit_mode;
mod edit_patch;
pub mod eval;
pub mod eval_bridge;
pub mod eval_js;
pub mod eval_py;
pub mod eval_py_bridge;
pub mod eval_py_exec;
pub mod eval_py_runtime;
pub mod python;
pub mod find;
pub mod file_mention;
pub mod fuzzy;
/// Wave 1 cross-crate compatibility shim for `gjc-session/src/ttsr.rs`; drop in Wave 2 once callers use [`js_trim`] directly.
pub mod hashline {
    pub use crate::js_trim;
}
pub mod image_resize;
pub mod job;
pub mod local;
pub mod lsp;
pub mod meta;
pub mod monitor;
pub mod move_session;
pub mod patch;
pub mod path;
pub mod path_trust;
pub mod prompt_text;
pub mod read;
pub mod recipe;
pub mod recipe_runners;
pub mod rules;
pub mod ssh;
pub mod ssh_config;
pub mod ssh_conn;
pub mod search;
pub mod search_tool_bm25;
pub mod pty;
pub mod skill;
pub mod sink;
pub mod telegram_send;
pub mod todo;
pub mod trunc;
pub mod truncate;
pub(crate) mod walk;
pub mod browser;
pub mod web_search;
pub mod write;
pub mod workflow_guard;

use std::sync::Arc;

use gjc_core::{AgentTool, ToolError};
use serde_json::Value;

pub use ast_edit::AstEditTool;
pub use ast_grep::AstGrepTool;
pub use bash::BashTool;
pub use bisect::BisectTool;
pub use debug::DebugTool;
pub use eval::EvalTool;
pub use python::PythonTool;
pub use edit::{EditMode, EditTool, edit_tool};
pub use edit_mode::{EditModeContext, EditModeSource, EditSettings, ReadSummarySettings, ResolvedEditMode};
pub use find::FindTool;
pub use lsp::LspTool;
pub use browser::BrowserTool;
pub use move_session::{MoveSessionTool, SessionRescope};
pub use read::ReadTool;
pub use recipe::RecipeTool;
pub use search::SearchTool;
pub use ssh::SshTool;
pub use search_tool_bm25::{DiscoverableTool, SearchToolBm25Tool, ToolDiscovery};
pub use telegram_send::TelegramSendTool;
pub use todo::TodoWriteTool;
pub use write::WriteTool;

/// 기본 활성 도구 목록(원본 print 모드 essential 순서 `read, bash, edit, write, search, find`).
/// edit는 모델·설정·환경에 따라 정해지는 모드를 따른다(`edit_mode`). 여기서는 설정 없이 기본 replace다.
/// `todo_write`는 목록에 없고 `tool_by_name("todo_write")`로만 얻는다.
///
/// 모든 도구는 결과 마무리([`meta::WithMetaNotice`])로 감싼 것이다. 원본도 도구 목록을 만들 때
/// `wrapToolWithMetaNotice`로 모두 감싼다(`tools/index.ts`).
pub fn builtin_tools() -> Vec<Arc<dyn AgentTool>> {
    builtin_tools_with(EditModeContext::new(EditSettings::default(), None), BashTool::default()).unwrap_or_default()
}

/// [`builtin_tools`]인데 read·search·edit가 같은 edit 모드 상태를 쥔다. 모델이 바뀌면 `ctx.set_model`만 부르면 설명·스키마·표시가 따라 바뀐다.
/// 무효 환경 변수(`GJC_EDIT_VARIANT`·`PI_EDIT_FUZZY*`)는 원본 `EditTool` 생성자처럼 여기서 오류가 된다.
/// `bash`는 설정(`async.enabled`)을 반영해 만든 것을 받는다.
pub fn builtin_tools_with(ctx: Arc<EditModeContext>, bash: BashTool) -> Result<Vec<Arc<dyn AgentTool>>, String> {
    builtin_tools_with_config(ctx, bash, meta::SpillConfig::default())
}

/// [`builtin_tools_with`] with explicit [`meta::SpillConfig`] (`#8037`: `tools.bashOutput*Bytes` / `tools.artifact*Bytes`).
pub fn builtin_tools_with_config(ctx: Arc<EditModeContext>, bash: BashTool, spill: meta::SpillConfig) -> Result<Vec<Arc<dyn AgentTool>>, String> {
    let read = ReadTool { ctx: Some(ctx.clone()), ..ReadTool::default() };
    let search = SearchTool { ctx: Some(ctx.clone()) };
    let tools: [Arc<dyn AgentTool>; 6] =
        [Arc::new(read), Arc::new(bash), Arc::new(EditTool::with_context(ctx)?), Arc::new(WriteTool), Arc::new(search), Arc::new(FindTool)];
    Ok(tools.into_iter().map(|t| meta::WithMetaNotice::wrap_with_config(t, spill.clone())).collect())
}

/// 이름으로 새 도구 인스턴스를 만든다(대소문자 구분 없음, 앞뒤 공백 무시). 모르는 이름은 `None`.
pub fn tool_by_name(name: &str) -> Option<Arc<dyn AgentTool>> {
    let n = name.trim().to_ascii_lowercase();
    let tool: Arc<dyn AgentTool> = match n.as_str() {
        "read" => Arc::new(ReadTool::default()),
        "bash" => Arc::new(BashTool::default()),
        "edit" => Arc::new(EditTool::default()),
        "write" => Arc::new(WriteTool),
        "search" => Arc::new(SearchTool::default()),
        "find" => Arc::new(FindTool),
        "todo_write" => Arc::new(TodoWriteTool::default()),
        _ => return None,
    };
    Some(meta::WithMetaNotice::wrap(tool))
}

/// 상태를 밖에서도 읽고 바꿀 수 있는 `todo_write`: (상태 핸들, 결과 마무리로 감싼 도구). 호스트의 `todo.list`·`todo.replace`가 도구와 같은 목록을 본다.
/// `persisted`는 세션 파일이 있는가(원본 `session.getSessionFile()`; details의 `storage`가 `session`이 된다).
pub fn shared_todo_write(persisted: bool) -> (Arc<TodoWriteTool>, Arc<dyn AgentTool>) {
    let handle = Arc::new(TodoWriteTool::with_storage(persisted));
    let tool: Arc<dyn AgentTool> = handle.clone();
    (handle, meta::WithMetaNotice::wrap(tool))
}

/// JS `\s`/`trim`이 공백으로 보는 문자(Rust `is_whitespace`와 U+0085, U+FEFF만 다르다).
pub fn is_js_whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// JS `trim()`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// JS `trimEnd()`.
pub fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}

/// JS `trimStart()`.
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// grep/ast-grep 한 줄(원본 `formatMatchLine`): 일치 줄은 `*`, 문맥 줄은 공백 접두, 앵커는 줄 번호(`*5|…`/` 9|…`).
pub fn format_match_line(line_number: usize, line: &str, is_match: bool) -> String {
    let marker = if is_match { '*' } else { ' ' };
    format!("{marker}{line_number}|{line}")
}

/// 필수 문자열 인자를 꺼낸다.
pub(crate) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| ToolError::new(format!("Missing required parameter: {key}")))
}

/// `spawn_blocking` 작업 실패를 도구 오류로 바꾼다.
pub(crate) fn join_err(e: tokio::task::JoinError) -> ToolError {
    ToolError::new(format!("Tool task failed: {e}"))
}

/// 정수면 소수점 없이, 아니면 최단 표기로.
pub(crate) fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

/// 초 단위 시간 표기: 정수면 `5`, 아니면 소수 한 자리(`0.5`). 원본 타임아웃 안내문과 같다.
pub(crate) fn seconds_text(secs: f64) -> String {
    if (secs - secs.round()).abs() < 1e-9 { fmt_num(secs.round()) } else { format!("{secs:.1}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_order_and_lookup() {
        let names: Vec<String> = builtin_tools().iter().map(|t| t.name().to_string()).collect();
        assert_eq!(names, ["read", "bash", "edit", "write", "search", "find"]);
        for n in names.iter().map(String::as_str).chain(["todo_write"]) {
            let t = tool_by_name(n).unwrap();
            assert_eq!(t.name(), n);
            assert_eq!(t.parameters()["properties"]["_i"], serde_json::json!({"type": "string"}), "{n}");
            assert!(!t.description().is_empty());
            assert_eq!(t.parameters()["type"], "object");
        }
        assert!(tool_by_name("nope").is_none());
    }
}

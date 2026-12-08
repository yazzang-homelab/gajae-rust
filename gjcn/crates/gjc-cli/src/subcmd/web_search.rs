//! `gjc web-search`(별칭 `q`) — 원본 `commands/web-search.ts`와 `cli/web-search-cli.ts`의 `runSearchCommand`.
//!
//! 세션 없이 `web_search` 도구와 같은 공급자 사슬로 한 번 검색하고, 도구 결과 렌더러(`gjc_ui::tool_render::web_search`)로
//! 긴 답을 허용해 그린다(접힘이면 답 6줄). 폭은 표준 출력 터미널 열(아니면 100)과 60 중 큰 값이다.
//! `--provider`는 설정의 선호 공급자보다 앞선다(`auto`도 설정을 덮는다). 실패면 오류 줄을 그리고 종료 1.
//!
//! 이식하지 않은 것: xAI 전용 플래그(`--xai-mode`·도메인·핸들·날짜·이미지/영상 이해·인용 끔)는 받기만 한다.
//! 이 재구현의 xAI 검색 공급자가 없어 쓸 곳이 없다.

use std::sync::Arc;

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, chalk, parse};
use gjc_core::{AgentTool, ToolContext};
use gjc_session::{Paths, Settings};
use gjc_ui::tool_render::ToolResultView;
use gjc_ui::tool_render::web_search::{SearchRenderArgs, render_search_result};
use serde_json::{Map, Value, json};

/// 원본 `["auto", ...SEARCH_PROVIDER_ORDER]`.
const PROVIDERS: [&str; 19] = ["auto", "duckduckgo", "insane", "tavily", "perplexity", "brave", "jina", "kimi", "anthropic", "gemini", "codex", "xai", "zai", "exa", "parallel", "kagi", "synthetic", "searxng", "keenable"];
const RECENCY: [&str; 4] = ["day", "week", "month", "year"];
const XAI_MODES: [&str; 3] = ["web", "x", "web_and_x"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("web-search", "Test web search providers");
    d.args = vec![ArgDef::new("query", "Search query text").multiple()];
    d.flags = vec![
        FlagDef::string("provider", "Search provider").options(&PROVIDERS),
        FlagDef::string("recency", "Recency filter").options(&RECENCY),
        FlagDef::integer("limit", "Max results to return").char('l'),
        FlagDef::string("xai-mode", "xAI mode").options(&XAI_MODES),
        FlagDef::string("allowed-domain", "xAI web_search allowed domains, comma-separated").multiple(),
        FlagDef::string("allowed-domains", "xAI web_search allowed domains, comma-separated").multiple(),
        FlagDef::string("excluded-domain", "xAI web_search excluded domains, comma-separated").multiple(),
        FlagDef::string("excluded-domains", "xAI web_search excluded domains, comma-separated").multiple(),
        FlagDef::string("allowed-x-handle", "xAI x_search allowed handles, comma-separated").multiple(),
        FlagDef::string("allowed-x-handles", "xAI x_search allowed handles, comma-separated").multiple(),
        FlagDef::string("excluded-x-handle", "xAI x_search excluded handles, comma-separated").multiple(),
        FlagDef::string("excluded-x-handles", "xAI x_search excluded handles, comma-separated").multiple(),
        FlagDef::string("from-date", "xAI x_search start date (ISO8601)"),
        FlagDef::string("to-date", "xAI x_search end date (ISO8601)"),
        FlagDef::boolean("image-understanding", "Enable xAI image understanding"),
        FlagDef::boolean("image-search", "Enable xAI web image search"),
        FlagDef::boolean("video-understanding", "Enable xAI X video understanding"),
        FlagDef::boolean("no-inline-citations", "Disable xAI inline citation markdown"),
        FlagDef::boolean("compact", "Render condensed output"),
    ];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let query = parsed.arg_all("query").map(|v| v.join(" ")).unwrap_or_default();
    if query.is_empty() {
        io.eprintln(&chalk::red("Error: Query is required"));
        io.code = 1;
        return Ok(());
    }
    let limit = parsed.flag_int("limit");
    // 원본: `Flags.integer`는 0·음수를 받으므로 여기서 거절한다.
    if limit.is_some_and(|n| n < 1) {
        io.eprintln(&chalk::red("Error: --limit must be a positive integer"));
        io.code = 1;
        return Ok(());
    }
    let expanded = parsed.flag_bool("compact") != Some(true);
    let cwd = std::env::current_dir().unwrap_or_default();
    let settings = match Paths::from_env() {
        Ok(paths) => Settings::load(&paths, &cwd),
        Err(e) => {
            io.eprintln(&chalk::red(&e));
            io.code = 1;
            return Ok(());
        }
    };
    let mut search_settings = crate::runtime::web_search_settings(&settings);
    // 원본 `resolveProviderChain({ preferredProvider: params.provider, … })`: 명령 인자가 있으면 설정 선호보다 앞선다.
    if let Some(p) = parsed.flag_str("provider") {
        search_settings.preferred = p.to_string();
    }
    let mut args = Map::new();
    args.insert("query".into(), json!(query));
    if let Some(n) = limit {
        args.insert("limit".into(), json!(n));
    }
    if let Some(r) = parsed.flag_str("recency") {
        args.insert("recency".into(), json!(r));
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            io.eprintln(&chalk::red(&e.to_string()));
            io.code = 1;
            return Ok(());
        }
    };
    let tool: Arc<gjc_tools::web_search::WebSearchTool> = gjc_tools::web_search::WebSearchTool::shared(search_settings, None);
    let outcome = runtime.block_on(tool.execute("cli-web-search", Value::Object(args), ToolContext::new(cwd)));
    let result = match outcome {
        Ok(r) => r,
        Err(e) => {
            io.eprintln(&chalk::red(&format!("Error: {}", e.0)));
            io.code = 1;
            return Ok(());
        }
    };
    let failed = result.details.as_ref().and_then(|d| d.get("error")).is_some_and(|e| !e.is_null() && e != "");
    gjc_ui::theme_state::init_theme(false, None, None, None, None, true);
    let theme = gjc_ui::theme_state::theme();
    let view = ToolResultView { content: result.content, details: result.details, is_error: result.is_error };
    let render_args = SearchRenderArgs { query: Some(query), allow_long_answer: true, max_answer_lines: (!expanded).then_some(6) };
    let mut component = render_search_result(&view, expanded, &theme, &render_args);
    let columns = gjc_tui::process_terminal::window_size(libc::STDOUT_FILENO).map(|(c, _)| c);
    let width = columns.unwrap_or(100).max(60);
    io.println(&component.render(width).join("\n"));
    if failed {
        io.code = 1;
    }
    Ok(())
}

//! `web_search` 도구(원본 `web/search/index.ts`, `provider.ts`): 공급자 사슬을 만들고 차례로 검색해 결과를 모델 글로 만든다.
//!
//! 공급자 선택 규칙(`resolveProviderChain`)은 원본 그대로다: 강제 공급자 → 활성 모델의 기본 공급자 → 모델 자격으로 직접 쓰는
//! `openai-compatible` → 설정의 대체 공급자 → 끝에 키 없는 DuckDuckGo. DuckDuckGo가 첫 순서가 아니면 3초 뒤에 미리 띄워 두는 헤지도 같다.
//!
//! # 구현한 공급자
//! `duckduckgo`, `keenable`(키 없는 공개 엔드포인트 + 선택 `KEENABLE_API_KEY`), `openai-compatible`(활성 모델의 `/responses`·`/chat/completions`), `brave`·`jina`·`tavily`(환경 변수 키).
//!
//! # 미구현(사슬에는 오르지만 검색하면 지원하지 않는다고 실패한다)
//! `anthropic`·`gemini`·`codex`·`xai`·`perplexity`·`kimi`·`zai`·`exa`·`parallel`·`kagi`·`synthetic`·`searxng`·`insane`.
//! 또 저장된 자격(`agent.db`)에서 키를 읽는 경로는 없다: 키는 환경 변수만 본다. 사슬 캐시(60초)와 TUI 렌더러도 없다.

mod chain;
mod compat;
mod providers;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use crate::prompt_text::wrap_untrusted_content;
pub use chain::{ActiveModel, SearchSettings, label_of};
use chain::{Provider, resolve_chain};
pub use providers::CODEX_DEFAULT_MODEL_PREFERENCES;

const DESCRIPTION: &str = include_str!("../../prompts/web_search.md");
const SCHEMA: &str = include_str!("../../prompts/web_search.schema.json");
const SYSTEM_PROMPT: &str = include_str!("../../prompts/web_search_system.md");

/// 키 없는 DuckDuckGo 헤지를 띄우는 지연(원본 `DDG_HEDGE_DELAY_MS`).
const DDG_HEDGE_DELAY: Duration = Duration::from_millis(3_000);
/// 공급자 상태 글에서 남기는 꼬리 길이(원본 `SEARCH_PROVIDER_STATUS_MAX_CHARS`, UTF-16 단위).
const STATUS_MAX: usize = 2_000;

/// 공급자 한 곳의 실패. 원본의 `SearchProviderError`(공급자·상태 포함)와 그냥 `Error`를 가른다.
#[derive(Debug, Clone)]
pub struct SearchError {
    pub provider: Option<String>,
    pub message: String,
    pub status: Option<u16>,
    pub aborted: bool,
}

impl SearchError {
    pub fn provider(provider: &str, message: impl Into<String>, status: Option<u16>) -> Self {
        Self { provider: Some(provider.to_string()), message: message.into(), status, aborted: false }
    }
    pub fn plain(message: impl Into<String>) -> Self {
        Self { provider: None, message: message.into(), status: None, aborted: false }
    }
    pub fn aborted() -> Self {
        Self { provider: None, message: "Operation aborted".to_string(), status: None, aborted: true }
    }
}

/// 공급자에 넘기는 공통 인자(원본 `SearchParams`에서 이 재구현이 쓰는 것).
#[derive(Clone)]
pub struct SearchParams {
    pub query: String,
    pub limit: Option<f64>,
    pub recency: Option<String>,
    pub system_prompt: &'static str,
    pub max_output_tokens: Option<f64>,
    pub num_search_results: Option<f64>,
    pub temperature: Option<f64>,
    pub hard_timeout_ms: Option<u64>,
    pub model: Option<ActiveModel>,
    pub cancel: gjc_core::Cancel,
}

/// 검색 결과 한 줄(원본 `SearchSource`).
#[derive(Debug, Clone, Default)]
pub struct Source {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
    pub published_date: Option<String>,
    pub age_seconds: Option<i64>,
}

impl Source {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("title".into(), json!(self.title));
        m.insert("url".into(), json!(self.url));
        if let Some(s) = &self.snippet {
            m.insert("snippet".into(), json!(s));
        }
        if let Some(s) = &self.published_date {
            m.insert("publishedDate".into(), json!(s));
        }
        if let Some(s) = self.age_seconds {
            m.insert("ageSeconds".into(), json!(s));
        }
        Value::Object(m)
    }
}

/// 인용(원본 `SearchCitation`).
#[derive(Debug, Clone)]
pub struct Citation {
    pub url: String,
    pub title: String,
    pub cited_text: Option<String>,
}

/// 공급자가 돌려준 결과(원본 `SearchResponse`).
#[derive(Debug, Clone, Default)]
pub struct SearchResponse {
    pub provider: String,
    pub answer: Option<String>,
    pub sources: Vec<Source>,
    pub citations: Option<Vec<Citation>>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub auth_mode: Option<String>,
}

impl SearchResponse {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("provider".into(), json!(self.provider));
        if let Some(a) = &self.answer {
            m.insert("answer".into(), json!(a));
        }
        m.insert("sources".into(), Value::Array(self.sources.iter().map(Source::to_json).collect()));
        if let Some(c) = &self.citations {
            let items = c.iter().map(|c| {
                let mut o = Map::new();
                o.insert("url".into(), json!(c.url));
                o.insert("title".into(), json!(c.title));
                if let Some(t) = &c.cited_text {
                    o.insert("citedText".into(), json!(t));
                }
                Value::Object(o)
            });
            m.insert("citations".into(), Value::Array(items.collect()));
        }
        if let Some(v) = &self.model {
            m.insert("model".into(), json!(v));
        }
        if let Some(v) = &self.request_id {
            m.insert("requestId".into(), json!(v));
        }
        if let Some(v) = &self.auth_mode {
            m.insert("authMode".into(), json!(v));
        }
        Value::Object(m)
    }
}

/// UTF-16 단위 길이(JS `string.length`).
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `text.slice(0, n)` 에 해당하는 앞부분(UTF-16 단위, 쌍을 끊지 않는다).
fn utf16_head(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if used + w > n {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// JS `status.slice(len - cap)`에 해당하는 꼬리.
fn utf16_tail(s: &str, n: usize) -> String {
    let total = utf16_len(s);
    if total <= n {
        return s.to_string();
    }
    let mut skip = total - n;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if skip >= w {
            skip -= w;
            continue;
        }
        if skip > 0 {
            skip = 0;
            continue;
        }
        out.push(c);
    }
    out
}

/// 공급자가 쓴 상태 글은 꼬리만 남기고 그 꼬리를 감싼다(원본 `frameSearchProviderStatus`).
pub fn frame_status(status: &str) -> String {
    wrap_untrusted_content(&utf16_tail(status, STATUS_MAX))
}

fn truncate_text(text: &str, max: usize) -> String {
    if utf16_len(text) <= max {
        return text.to_string();
    }
    format!("{}…", utf16_head(text, max.saturating_sub(1)))
}

fn count_label(label: &str, n: usize) -> String {
    format!("{n} {label}{}", if n == 1 { "" } else { "s" })
}

/// 원본 `formatAge`(`utils/src/format.ts`).
fn format_age(age: Option<i64>) -> String {
    let Some(secs) = age.filter(|a| *a != 0) else { return String::new() };
    let mins = secs.div_euclid(60);
    let hours = mins.div_euclid(60);
    let days = hours.div_euclid(24);
    let (weeks, months) = (days.div_euclid(7), days.div_euclid(30));
    if months > 0 {
        format!("{months}mo ago")
    } else if weeks > 0 {
        format!("{weeks}w ago")
    } else if days > 0 {
        format!("{days}d ago")
    } else if hours > 0 {
        format!("{hours}h ago")
    } else if mins > 0 {
        format!("{mins}m ago")
    } else {
        "just now".to_string()
    }
}

/// 원본 `formatSearchResponseForLlm`.
pub fn format_response(r: &SearchResponse) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(answer) = r.answer.as_ref().filter(|a| !a.is_empty()) {
        parts.push(answer.clone());
        if !r.sources.is_empty() {
            parts.push("\n## Sources".to_string());
            parts.push(count_label("source", r.sources.len()));
        }
    }
    for (i, src) in r.sources.iter().enumerate() {
        let age = Some(format_age(src.age_seconds)).filter(|a| !a.is_empty()).or_else(|| src.published_date.clone().filter(|d| !d.is_empty()));
        let age_part = age.map(|a| format!(" ({a})")).unwrap_or_default();
        parts.push(format!("[{}] {}{}\n    {}", i + 1, src.title, age_part, src.url));
        if let Some(s) = src.snippet.as_ref().filter(|s| !s.is_empty()) {
            parts.push(format!("    {}", truncate_text(s, 240)));
        }
    }
    if let Some(cites) = r.citations.as_ref().filter(|c| !c.is_empty()) {
        parts.push("\n## Citations".to_string());
        parts.push(count_label("citation", cites.len()));
        for (i, c) in cites.iter().enumerate() {
            let title = if c.title.is_empty() { &c.url } else { &c.title };
            parts.push(format!("[{}] {}\n    {}", i + 1, title, c.url));
            if let Some(t) = c.cited_text.as_ref().filter(|t| !t.is_empty()) {
                parts.push(format!("    {}", truncate_text(t, 240)));
            }
        }
    }
    wrap_untrusted_content(&parts.join("\n"))
}

/// 공급자 오류를 모델에 보일 글로(원본 `formatProviderError`).
fn format_provider_error(e: &SearchError, provider: &Provider) -> String {
    if e.provider.is_some() {
        let who = e.provider.as_deref().unwrap_or_default();
        if who == "anthropic" && e.status == Some(404) {
            return "Anthropic web search returned 404 (model or endpoint not found).".to_string();
        }
        if matches!(e.status, Some(401 | 403)) {
            if who == "zai" {
                return e.message.clone();
            }
            return format!("{} authorization failed ({}). Check API key or base URL.", chain::label_of(who), e.status.unwrap_or(0));
        }
        return e.message.clone();
    }
    if e.message.is_empty() { format!("Unknown error from {}", provider.label()) } else { e.message.clone() }
}

fn format_failure(e: &SearchError, provider: &Provider) -> String {
    if e.provider.is_some() { e.message.clone() } else { format!("{}: {}", provider.id(), format_provider_error(e, provider)) }
}

fn format_failure_list(failures: &[(Provider, SearchError)]) -> String {
    failures.iter().map(|(p, e)| format_failure(e, p)).collect::<Vec<_>>().join("; ")
}

/// 현재 해(JS `new Date().getFullYear()`, UTC 기준 근사가 아니라 지역 시각 대신 UTC를 쓴다: 연말연시 몇 시간만 다를 수 있다).
fn current_year() -> i64 {
    let days = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) / 86_400) as i64;
    providers::civil_from_days(days).0
}

/// 질의의 `202x`를 올해로 바꾼다(원본 `query.replace(/202\d/g, year)`).
fn rewrite_years(query: &str, year: i64) -> String {
    let b = query.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < query.len() {
        if b.get(i..i + 3) == Some(b"202") && b.get(i + 3).is_some_and(u8::is_ascii_digit) {
            out.push_str(&year.to_string());
            i += 4;
        } else {
            let c = query[i..].chars().next().unwrap_or(' ');
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// `web_search` 도구.
pub struct WebSearchTool {
    settings: SearchSettings,
    model: Mutex<Option<ActiveModel>>,
}

impl WebSearchTool {
    pub fn shared(settings: SearchSettings, model: Option<ActiveModel>) -> Arc<Self> {
        Arc::new(Self { settings, model: Mutex::new(model) })
    }

    /// 활성 모델이 바뀌면 부른다(원본은 호출마다 `session.model`을 읽는다).
    pub fn set_model(&self, model: Option<ActiveModel>) {
        *self.model.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = model;
    }

    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        let query = crate::req_str(args, "query")?;
        let num = |k: &str| args.get(k).and_then(Value::as_f64);
        let model = self.model.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let params = SearchParams {
            query: rewrite_years(query, current_year()),
            limit: num("limit"),
            recency: args.get("recency").and_then(Value::as_str).map(str::to_string),
            system_prompt: SYSTEM_PROMPT,
            max_output_tokens: num("max_tokens"),
            num_search_results: num("num_search_results"),
            temperature: num("temperature"),
            hard_timeout_ms: self.settings.hard_timeout_ms,
            model: model.clone(),
            cancel: ctx.cancel.clone(),
        };
        let providers = resolve_chain(&self.settings, model.as_ref());
        self.execute(params, providers, ctx).await
    }

    async fn execute(&self, params: SearchParams, providers: Vec<Provider>, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        let ddg_index = providers.iter().position(|p| p.id() == "duckduckgo");
        let mut hedge: Option<tokio::task::JoinHandle<Result<SearchResponse, SearchError>>> = None;
        let hedge_timer = tokio::time::sleep(DDG_HEDGE_DELAY);
        tokio::pin!(hedge_timer);
        let mut failures: Vec<(Provider, SearchError)> = Vec::new();
        let mut last = providers.first().cloned();
        let hedge_armed = ddg_index.is_some_and(|i| i > 0);
        for provider in &providers {
            last = Some(provider.clone());
            let is_ddg = provider.id() == "duckduckgo";
            let result = if is_ddg && hedge_armed {
                // 이미 돌고 있는 헤지가 있으면 그것을 쓴다. 아직 안 띄웠으면 지금 곧바로 직접 돌린다.
                match hedge.take() {
                    Some(h) => h.await.unwrap_or_else(|e| Err(SearchError::plain(format!("web search task failed: {e}")))),
                    None => provider.search(&params).await,
                }
            } else if hedge_armed && hedge.is_none() {
                // 앞선 공급자가 도는 동안 3초가 지나면 DuckDuckGo를 미리 띄운다.
                let ddg = providers[ddg_index.unwrap_or(0)].clone();
                let p = params.clone();
                let primary = provider.search(&params);
                tokio::pin!(primary);
                let mut spawned = false;
                loop {
                    tokio::select! {
                        r = &mut primary => break r,
                        () = &mut hedge_timer, if !spawned => {
                            spawned = true;
                            let (ddg, p) = (ddg.clone(), p.clone());
                            hedge = Some(tokio::spawn(async move { ddg.search(&p).await }));
                        }
                    }
                }
            } else {
                provider.search(&params).await
            };
            match result {
                Ok(response) => {
                    if let Some(h) = hedge.take() {
                        h.abort();
                    }
                    let text = format_response(&response);
                    let warning = (!failures.is_empty()).then(|| format!("Web search provider fallback: {}; using {}.", format_failure_list(&failures), provider.label()));
                    let model_text = if warning.is_some() {
                        format!("Warning: Web search provider fallback: {}; using {}.\n\n{}", frame_status(&format_failure_list(&failures)), provider.label(), text)
                    } else {
                        text
                    };
                    let mut details = Map::new();
                    details.insert("response".into(), response.to_json());
                    if let Some(w) = warning {
                        details.insert("warning".into(), json!(w));
                    }
                    return Ok(ToolResult::text(model_text).with_details(Value::Object(details)));
                }
                Err(e) => {
                    if e.aborted || ctx.cancel.is_cancelled() {
                        if let Some(h) = hedge.take() {
                            h.abort();
                        }
                        return Err(ToolError::new("Operation aborted"));
                    }
                    failures.push((provider.clone(), e));
                }
            }
        }
        if let Some(h) = hedge.take() {
            h.abort();
        }
        let Some(last_provider) = last else { return Err(ToolError::new("No web search provider available")) };
        let base = failures.last().map(|(p, e)| format_provider_error(e, p)).unwrap_or_else(|| format!("Unknown error from {}", last_provider.label()));
        let failure_text = format_failure_list(&failures);
        let message = if providers.len() > 1 { format!("All web search providers failed: {failure_text}") } else { base };
        let model_text = if providers.len() > 1 { format!("Error: All web search providers failed: {}", frame_status(&failure_text)) } else { format!("Error: {}", frame_status(&message)) };
        let details = json!({"response": {"provider": last_provider.id(), "sources": []}, "error": message});
        Ok(ToolResult::text(model_text).with_details(details))
    }
}

impl AgentTool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        serde_json::from_str(SCHEMA).unwrap_or(Value::Null)
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move { self.run(&args, &ctx).await })
    }
}

#[cfg(test)]
mod tests;

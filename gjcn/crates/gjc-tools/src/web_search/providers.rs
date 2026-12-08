//! 단순 REST 공급자들: DuckDuckGo(원본 `providers/duckduckgo.ts`), Brave·Jina·Tavily(`brave.ts`·`jina.ts`·`tavily.ts`)와 공통 도우미(`providers/utils.ts`, `utils.ts`).

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use super::{SearchError, SearchParams, SearchResponse, Source};

/// 원본 `providers/codex.ts`의 `DEFAULT_MODEL_PREFERENCES` (#7862).
pub const CODEX_DEFAULT_MODEL_PREFERENCES: [&str; 3] = ["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-luna"];

/// 원본 `SEARCH_API_TIMEOUT_MS`·`SEARCH_LLM_TIMEOUT_MS`·`SEARCH_HARD_TIMEOUT_MS`.
pub const API_TIMEOUT_MS: u64 = 15_000;
pub const LLM_TIMEOUT_MS: u64 = 120_000;

pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(gjc_ai::default_client)
}

/// 취소와 시간 제한을 건 채로 요청 하나(응답 본문 읽기까지)를 돌린다(원본 `withHardTimeout`). 사용자가 `web_search.timeout`을 정했으면 그 값이 종류별 기본값을 덮는다.
pub async fn limited<T>(p: &SearchParams, class_ms: u64, fut: impl Future<Output = Result<T, SearchError>>) -> Result<T, SearchError> {
    let ms = p.hard_timeout_ms.unwrap_or(class_ms);
    tokio::select! {
        () = p.cancel.cancelled() => Err(SearchError::aborted()),
        r = tokio::time::timeout(Duration::from_millis(ms), fut) => r.unwrap_or_else(|_| Err(SearchError::plain("The operation timed out."))),
    }
}

/// 전송 실패를 Bun `fetch`가 내는 글로 맞춘다.
pub fn net_error(e: &reqwest::Error) -> SearchError {
    if e.is_connect() {
        return SearchError::plain("Unable to connect. Is the computer able to access the url?");
    }
    SearchError::plain(e.to_string())
}

/// 원본 `classifyProviderHttpError`.
pub fn classify_http_error(provider: &str, status: u16, body: &str) -> Option<SearchError> {
    static CREDIT: OnceLock<Regex> = OnceLock::new();
    let credit = CREDIT.get_or_init(|| Regex::new(r"(?i)credits?\s*(?:exhausted|exceeded)|quota|insufficient").unwrap_or_else(|_| unreachable!()));
    if credit.is_match(body) {
        return Some(SearchError::provider(provider, format!("{provider}: credits exhausted"), Some(status)));
    }
    let message = match status {
        402 => format!("{provider}: 402 credits exhausted"),
        401 => format!("{provider}: 401 unauthorized"),
        403 => format!("{provider}: 403 forbidden"),
        _ => return None,
    };
    Some(SearchError::provider(provider, message, Some(status)))
}

/// 원본 `clampNumResults`.
fn clamp_num(value: Option<f64>, default: usize, max: usize) -> usize {
    match value {
        Some(v) if v != 0.0 && !v.is_nan() => v.clamp(1.0, max as f64) as usize,
        _ => default,
    }
}

fn num_results(p: &SearchParams) -> Option<f64> {
    p.num_search_results.or(p.limit)
}

/// `application/x-www-form-urlencoded` 값 인코딩(`URLSearchParams`).
fn form_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 쿼리·경로 조각 인코딩(`encodeURIComponent`).
fn uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------- 날짜 ----------

/// 1970-01-01부터의 일수 → (연, 월, 일).
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 지역 시각 → 에포크 초(JS가 시간대 없는 날짜를 지역 시각으로 읽는 것과 같다).
fn local_to_epoch(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    // SAFETY: `mktime`은 채운 `tm`만 읽고 쓴다.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = (y - 1900) as i32;
        tm.tm_mon = (mo - 1) as i32;
        tm.tm_mday = d as i32;
        tm.tm_hour = h as i32;
        tm.tm_min = mi as i32;
        tm.tm_sec = s as i32;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    }
}

/// JS `new Date(text).getTime()`(초)에서 이 도구가 만나는 꼴만: ISO 8601(날짜만이면 UTC, 시각만 있고 시간대 없으면 지역)과 `Month D, YYYY`.
fn parse_date_epoch(text: &str) -> Option<i64> {
    static ISO: OnceLock<Regex> = OnceLock::new();
    static LONG: OnceLock<Regex> = OnceLock::new();
    let iso = ISO.get_or_init(|| Regex::new(r"^(\d{4})-(\d{1,2})-(\d{1,2})(?:[T ](\d{1,2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?)?\s*(Z|[+-]\d{2}:?\d{2})?$").unwrap_or_else(|_| unreachable!()));
    let long = LONG.get_or_init(|| Regex::new(r"^([A-Za-z]{3,9})\.? (\d{1,2}), (\d{4})$").unwrap_or_else(|_| unreachable!()));
    let t = text.trim();
    if let Some(c) = iso.captures(t) {
        let n = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<i64>().ok());
        let (y, mo, d) = (n(1)?, n(2)?, n(3)?);
        if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
            return None;
        }
        let (h, mi, s) = (n(4).unwrap_or(0), n(5).unwrap_or(0), n(6).unwrap_or(0));
        let has_time = c.get(4).is_some();
        return Some(match c.get(7).map(|m| m.as_str()) {
            Some(z) => {
                let off = if z == "Z" {
                    0
                } else {
                    let digits: String = z[1..].chars().filter(char::is_ascii_digit).collect();
                    let (oh, om) = (digits[..2].parse::<i64>().ok()?, digits[2..].parse::<i64>().ok()?);
                    (oh * 3600 + om * 60) * if z.starts_with('-') { -1 } else { 1 }
                };
                days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s - off
            }
            None if has_time => local_to_epoch(y, mo, d, h, mi, s),
            None => days_from_civil(y, mo, d) * 86_400,
        });
    }
    if let Some(c) = long.captures(t) {
        let month = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|m| c[1].to_lowercase().starts_with(m))? as i64 + 1;
        return Some(local_to_epoch(c[3].parse().ok()?, month, c[2].parse().ok()?, 0, 0, 0));
    }
    None
}

/// 원본 `dateToAgeSeconds`.
pub fn date_to_age_seconds(text: Option<&str>) -> Option<i64> {
    let epoch = parse_date_epoch(text?)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(now - epoch)
}

// ---------- DuckDuckGo ----------

const HTML_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
const LITE_ENDPOINT: &str = "https://lite.duckduckgo.com/lite/";
const USER_AGENTS: [&str; 3] = [
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36",
    "Mozilla/5.0 (X11; Linux x86_64; rv:125.0) Gecko/20100101 Firefox/125.0",
];
const BACKOFF_MS: [u64; 3] = [0, 400, 800];

struct Parsed {
    title: String,
    url: String,
    snippet: Option<String>,
}

fn decode_entities(input: &str) -> String {
    static NUM: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (dec, hex) = NUM.get_or_init(|| (Regex::new(r"&#(\d+);").unwrap_or_else(|_| unreachable!()), Regex::new(r"(?i)&#x([0-9a-f]+);").unwrap_or_else(|_| unreachable!())));
    let s = input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"");
    static APOS: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (a1, a2) = APOS.get_or_init(|| (Regex::new(r"(?i)&#0*39;|&#x0*27;|&apos;").unwrap_or_else(|_| unreachable!()), Regex::new(r"(?i)&#x0*2f;").unwrap_or_else(|_| unreachable!())));
    let s = a1.replace_all(&s, "'");
    let s = a2.replace_all(&s, "/");
    let s = dec.replace_all(&s, |c: &regex::Captures| c[1].parse::<u32>().ok().and_then(char::from_u32).map_or_else(String::new, |ch| ch.to_string()));
    let s = hex.replace_all(&s, |c: &regex::Captures| u32::from_str_radix(&c[1], 16).ok().and_then(char::from_u32).map_or_else(String::new, |ch| ch.to_string()));
    s.replace("&nbsp;", " ")
}

fn clean_text(fragment: &str) -> String {
    static TAGS: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (tags, ws) = TAGS.get_or_init(|| (Regex::new(r"<[^>]+>").unwrap_or_else(|_| unreachable!()), Regex::new(r"\s+").unwrap_or_else(|_| unreachable!())));
    let stripped = tags.replace_all(fragment, "");
    ws.replace_all(&decode_entities(&stripped), " ").trim().to_string()
}

/// 결과 링크를 실제 목적지로 푼다. 쓸 수 없거나 DuckDuckGo 내부 링크면 `None`(원본 `decodeResultUrl`).
fn decode_result_url(href: &str) -> Option<String> {
    let mut h = decode_entities(href.trim());
    if h.is_empty() || h.starts_with('#') {
        return None;
    }
    if h.starts_with("//") {
        h = format!("https:{h}");
    }
    let base = reqwest::Url::parse("https://duckduckgo.com").ok()?;
    let parsed = base.join(&h).ok()?;
    if let Some((_, uddg)) = parsed.query_pairs().find(|(k, _)| k == "uddg") {
        let target = reqwest::Url::parse(&uddg).ok()?;
        if target.scheme() != "http" && target.scheme() != "https" {
            return None;
        }
        if target.host_str().is_some_and(|h| h.ends_with("duckduckgo.com")) {
            return None;
        }
        return Some(target.to_string());
    }
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if parsed.host_str().is_some_and(|h| h.ends_with("duckduckgo.com")) {
        return None;
    }
    Some(parsed.to_string())
}

fn parse_results(html: &str, title_re: &str, snippet_re: &str) -> Vec<Parsed> {
    let (Ok(title_re), Ok(snippet_re)) = (Regex::new(title_re), Regex::new(snippet_re)) else { return Vec::new() };
    let snippets: Vec<String> = snippet_re.captures_iter(html).map(|c| clean_text(&c[1])).collect();
    let mut results = Vec::new();
    for (idx, m) in title_re.captures_iter(html).enumerate() {
        let url = decode_result_url(&m[1]);
        let title = clean_text(&m[2]);
        let snippet = snippets.get(idx).filter(|s| !s.is_empty()).cloned();
        let Some(url) = url.filter(|_| !title.is_empty()) else { continue };
        results.push(Parsed { title, url, snippet });
    }
    results
}

fn parse_html(html: &str) -> Vec<Parsed> {
    parse_results(html, r#"(?i)<a\b[^>]*class="[^"]*\bresult__a\b[^"]*"[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#, r#"(?i)<a\b[^>]*class="[^"]*\bresult__snippet\b[^"]*"[^>]*>([\s\S]*?)</a>"#)
}

fn parse_lite(html: &str) -> Vec<Parsed> {
    parse_results(html, r#"(?i)<a\b[^>]*class="[^"]*\bresult-link\b[^"]*"[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#, r#"(?i)<td\b[^>]*class="[^"]*\bresult-snippet\b[^"]*"[^>]*>([\s\S]*?)</td>"#)
}

async fn fetch_and_parse(p: &SearchParams, lite: bool, df: Option<&str>, user_agent: &str) -> Result<Vec<Parsed>, SearchError> {
    let url = if lite { LITE_ENDPOINT } else { HTML_ENDPOINT };
    let mut body = format!("q={}", form_encode(&p.query));
    if let Some(df) = df {
        body.push_str(&format!("&df={df}"));
    }
    let request = client()
        .post(url)
        .header("User-Agent", user_agent)
        .header("Accept", "text/html,application/xhtml+xml")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept-Language", "en-US,en;q=0.9")
        .body(body)
        .send();
    let (status, text) = limited(p, API_TIMEOUT_MS, async {
        let r = request.await.map_err(|e| net_error(&e))?;
        let status = r.status().as_u16();
        let text = r.text().await.map_err(|e| net_error(&e))?;
        Ok((status, text))
    })
    .await?;
    if status == 202 {
        return Err(SearchError::provider("duckduckgo", "duckduckgo: rate-limited (202)", Some(202)));
    }
    if !(200..300).contains(&status) {
        if let Some(c) = classify_http_error("duckduckgo", status, &text) {
            return Err(c);
        }
        return Err(SearchError::provider("duckduckgo", format!("DuckDuckGo error ({status})"), Some(status)));
    }
    let parsed = if lite { parse_lite(&text) } else { parse_html(&text) };
    if parsed.is_empty() {
        return Err(SearchError::provider("duckduckgo", "duckduckgo: no parseable results (possible block)", None));
    }
    Ok(parsed)
}

pub async fn duckduckgo(p: &SearchParams) -> Result<SearchResponse, SearchError> {
    let n = clamp_num(num_results(p), 10, 20);
    let df = p.recency.as_deref().map(|r| match r {
        "day" => "d",
        "week" => "w",
        "month" => "m",
        _ => "y",
    });
    let attempts = [false, true, false];
    let mut last: Option<SearchError> = None;
    for (attempt, lite) in attempts.iter().enumerate() {
        if p.cancel.is_cancelled() {
            return Err(SearchError::aborted());
        }
        if BACKOFF_MS[attempt] > 0 {
            tokio::select! {
                () = p.cancel.cancelled() => return Err(SearchError::aborted()),
                () = tokio::time::sleep(Duration::from_millis(BACKOFF_MS[attempt])) => {}
            }
        }
        match fetch_and_parse(p, *lite, df, USER_AGENTS[attempt % USER_AGENTS.len()]).await {
            Ok(parsed) => {
                let sources = parsed.into_iter().take(n).map(|r| Source { title: r.title, url: r.url, snippet: r.snippet, ..Source::default() }).collect();
                return Ok(SearchResponse { provider: "duckduckgo".into(), sources, ..SearchResponse::default() });
            }
            Err(e) => {
                if p.cancel.is_cancelled() || e.aborted {
                    return Err(SearchError::aborted());
                }
                last = Some(e);
            }
        }
    }
    match last {
        Some(e) if e.provider.is_some() => Err(e),
        Some(e) => Err(SearchError::provider("duckduckgo", format!("DuckDuckGo search failed after {} attempts: {}", attempts.len(), e.message), None)),
        None => Err(SearchError::provider("duckduckgo", format!("DuckDuckGo search failed after {} attempts", attempts.len()), None)),
    }
}

// ---------- 키가 필요한 REST 공급자 ----------

/// 원본 `getEnvApiKey`(`$credentialEnv`): 프로젝트 `.env` 층이 넣은 값은 쓰지 않는다.
fn env_key(name: &str) -> Option<String> {
    gjc_core::startup_env::credential_var(name)
}

/// 요청 하나를 보내 (상태, 본문 글, 응답 머리)를 받는다.
async fn send(p: &SearchParams, request: reqwest::RequestBuilder) -> Result<(u16, String, reqwest::header::HeaderMap), SearchError> {
    limited(p, API_TIMEOUT_MS, async {
        let r = request.send().await.map_err(|e| net_error(&e))?;
        let (status, headers) = (r.status().as_u16(), r.headers().clone());
        let text = r.text().await.map_err(|e| net_error(&e))?;
        Ok((status, text, headers))
    })
    .await
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub async fn brave(p: &SearchParams) -> Result<SearchResponse, SearchError> {
    let n = clamp_num(num_results(p), 10, 20);
    let Some(key) = env_key("BRAVE_API_KEY") else { return Err(SearchError::plain("BRAVE_API_KEY not found. Set it in environment or .env file.")) };
    let mut url = format!("https://api.search.brave.com/res/v1/web/search?q={}&count={n}&extra_snippets=true", form_encode(&p.query));
    if let Some(r) = p.recency.as_deref() {
        url.push_str(&format!("&freshness={}", match r { "day" => "pd", "week" => "pw", "month" => "pm", _ => "py" }));
    }
    let (status, text, headers) = send(p, client().get(url).header("Accept", "application/json").header("X-Subscription-Token", key)).await?;
    if !(200..300).contains(&status) {
        if let Some(c) = classify_http_error("brave", status, &text) {
            return Err(c);
        }
        return Err(SearchError::provider("brave", format!("Brave API error ({status}): {text}"), Some(status)));
    }
    let data: Value = serde_json::from_str(&text).map_err(|e| SearchError::plain(format!("JSON Parse error: {e}")))?;
    let request_id = ["x-request-id", "request-id"].iter().find_map(|h| headers.get(*h).and_then(|v| v.to_str().ok())).map(str::to_string);
    let mut sources = Vec::new();
    for r in data.pointer("/web/results").and_then(Value::as_array).into_iter().flatten() {
        let Some(url) = str_of(r, "url").filter(|u| !u.is_empty()) else { continue };
        let mut snippets: Vec<String> = Vec::new();
        if let Some(d) = str_of(r, "description").map(str::trim).filter(|d| !d.is_empty()) {
            snippets.push(d.to_string());
        }
        for s in r.get("extra_snippets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            let s = s.trim();
            if s.is_empty() || snippets.iter().any(|x| x == s) {
                continue;
            }
            snippets.push(s.to_string());
        }
        let age = str_of(r, "age").map(str::to_string);
        sources.push(Source {
            title: str_of(r, "title").unwrap_or(url).to_string(),
            url: url.to_string(),
            snippet: (!snippets.is_empty()).then(|| snippets.join("\n")),
            age_seconds: date_to_age_seconds(age.as_deref()),
            published_date: age,
        });
    }
    sources.truncate(n);
    Ok(SearchResponse { provider: "brave".into(), sources, request_id, ..SearchResponse::default() })
}

pub async fn jina(p: &SearchParams) -> Result<SearchResponse, SearchError> {
    let Some(key) = env_key("JINA_API_KEY") else { return Err(SearchError::plain("JINA_API_KEY not found. Set it in environment or .env file.")) };
    let url = format!("https://s.jina.ai/{}", uri_component(&p.query));
    let (status, text, _) = send(p, client().get(url).header("Accept", "application/json").header("Authorization", format!("Bearer {key}"))).await?;
    if !(200..300).contains(&status) {
        if let Some(c) = classify_http_error("jina", status, &text) {
            return Err(c);
        }
        return Err(SearchError::provider("jina", format!("Jina API error ({status}): {text}"), Some(status)));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|e| SearchError::plain(format!("JSON Parse error: {e}")))?;
    let mut sources = Vec::new();
    for r in payload.get("data").and_then(Value::as_array).into_iter().flatten() {
        let Some(url) = str_of(r, "url").filter(|u| !u.is_empty()) else { continue };
        sources.push(Source { title: str_of(r, "title").unwrap_or(url).to_string(), url: url.to_string(), snippet: str_of(r, "content").map(str::to_string), ..Source::default() });
    }
    // 원본은 개수가 0이 아닐 때만 자른다(`params.num_results ? slice : all`).
    if let Some(n) = num_results(p).filter(|n| *n != 0.0 && !n.is_nan()) {
        sources.truncate(n.max(0.0) as usize);
    }
    Ok(SearchResponse { provider: "jina".into(), sources, ..SearchResponse::default() })
}

fn tavily_message(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Object(_) => ["detail", "error", "message"].iter().find_map(|k| v.get(*k).and_then(tavily_message)),
        _ => None,
    }
}

pub async fn tavily(p: &SearchParams) -> Result<SearchResponse, SearchError> {
    let n = clamp_num(num_results(p), 5, 20);
    let Some(key) = env_key("TAVILY_API_KEY") else { return Err(SearchError::plain("Tavily credentials not found. Set TAVILY_API_KEY or configure an API key for provider \"tavily\".")) };
    let mut body = serde_json::Map::new();
    body.insert("query".into(), p.query.clone().into());
    body.insert("search_depth".into(), "basic".into());
    body.insert("max_results".into(), n.into());
    body.insert("include_answer".into(), "advanced".into());
    body.insert("include_raw_content".into(), false.into());
    if let Some(r) = &p.recency {
        body.insert("time_range".into(), r.clone().into());
    }
    let request = client().post("https://api.tavily.com/search").header("Content-Type", "application/json").header("Authorization", format!("Bearer {key}")).body(Value::Object(body).to_string());
    let (status, text, _) = send(p, request).await?;
    if !(200..300).contains(&status) {
        if let Some(c) = classify_http_error("tavily", status, &text) {
            return Err(c);
        }
        let mut message = text.trim().to_string();
        if message.is_empty() {
            message = reqwest::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or_default().to_string();
        } else if let Some(m) = serde_json::from_str::<Value>(&text).ok().as_ref().and_then(tavily_message) {
            message = m;
        }
        return Err(SearchError::provider("tavily", format!("Tavily API error ({status}): {message}"), Some(status)));
    }
    let r: Value = serde_json::from_str(&text).map_err(|e| SearchError::plain(format!("JSON Parse error: {e}")))?;
    let mut sources = Vec::new();
    for item in r.get("results").and_then(Value::as_array).into_iter().flatten() {
        let Some(url) = str_of(item, "url").filter(|u| !u.is_empty()) else { continue };
        let date = str_of(item, "published_date").map(str::to_string);
        sources.push(Source {
            title: str_of(item, "title").unwrap_or(url).to_string(),
            url: url.to_string(),
            snippet: str_of(item, "content").map(str::to_string),
            age_seconds: date_to_age_seconds(date.as_deref()),
            published_date: date,
        });
    }
    sources.truncate(n);
    Ok(SearchResponse {
        provider: "tavily".into(),
        answer: str_of(&r, "answer").map(str::trim).filter(|a| !a.is_empty()).map(str::to_string),
        sources,
        request_id: str_of(&r, "request_id").map(str::to_string),
        auth_mode: Some("api_key".into()),
        ..SearchResponse::default()
    })
}

// ---------- Keenable (#7160 / #7849) ----------

pub const KEENABLE_SEARCH_URL: &str = "https://api.keenable.ai/v1/search";
pub const KEENABLE_PUBLIC_SEARCH_URL: &str = "https://api.keenable.ai/v1/search/public";
pub const KEENABLE_APP_TITLE: &str = "Gajae-Code";
const KEENABLE_DEFAULT_NUM_RESULTS: usize = 10;
const KEENABLE_MAX_NUM_RESULTS: usize = 50;
const KEENABLE_MAX_ERROR_MESSAGE_CHARS: usize = 200;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn keenable_malformed<T>(detail: &str) -> Result<T, SearchError> {
    Err(SearchError::provider("keenable", format!("Keenable API returned malformed response body ({detail})"), Some(502)))
}

fn is_unicode_format_char(c: char) -> bool {
    let cp = u32::from(c);
    matches!(
        cp,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// 원본 `boundErrorMessage`: 공백·제어(`Cc`)·서식(`Cf`) 문자를 단일 공백으로 접고 200 UTF-16 코드 유닛으로 자른다.
pub(super) fn bound_error_message(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_ws = true;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() || is_unicode_format_char(c) {
            if !in_ws {
                collapsed.push(' ');
                in_ws = true;
            }
        } else {
            collapsed.push(c);
            in_ws = false;
        }
    }
    if collapsed.ends_with(' ') {
        collapsed.pop();
    }
    if super::utf16_len(&collapsed) <= KEENABLE_MAX_ERROR_MESSAGE_CHARS {
        collapsed
    } else {
        format!("{}…", super::utf16_head(&collapsed, KEENABLE_MAX_ERROR_MESSAGE_CHARS - 1))
    }
}

fn keenable_error_message(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Object(_) => ["message", "error", "detail"].iter().find_map(|k| v.get(*k).and_then(keenable_error_message)),
        _ => None,
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 에포크 밀리초 → JS `Date.prototype.toISOString()` (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub(super) fn iso8601_utc_from_epoch_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1_000);
    let millis = ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

/// 원본 `keenable.ts`의 `buildRequestBody`.
pub(super) fn build_keenable_request_body(query: &str, num: Option<f64>, recency: Option<&str>, now_ms: i64) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("query".into(), query.into());
    body.insert("max_results".into(), clamp_num(num, KEENABLE_DEFAULT_NUM_RESULTS, KEENABLE_MAX_NUM_RESULTS).into());
    if let Some(days) = recency.and_then(|r| match r {
        "day" => Some(1i64),
        "week" => Some(7),
        "month" => Some(30),
        "year" => Some(365),
        _ => None,
    }) {
        body.insert("published_after".into(), iso8601_utc_from_epoch_ms(now_ms - days * DAY_MS).into());
    }
    Value::Object(body)
}

/// 원본 `parseSearchResponse` + `toSource` + unusable-rows 검사 (#7849).
pub(super) fn parse_keenable_response(value: &Value, max_results: usize) -> Result<Vec<Source>, SearchError> {
    let Some(record) = value.as_object() else {
        return keenable_malformed("expected a JSON object");
    };
    let Some(results) = record.get("results").and_then(Value::as_array) else {
        return keenable_malformed("results must be an array");
    };
    let mut sources = Vec::new();
    for row in results {
        let Some(obj) = row.as_object() else { continue };
        let Some(url) = obj.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) else { continue };
        let title = obj.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).unwrap_or(url).to_string();
        let snippet = obj.get("snippet").and_then(Value::as_str).map(collapse_ws).filter(|s| !s.is_empty());
        let published_date = obj.get("published_at").and_then(Value::as_str).map(str::to_string);
        sources.push(Source { title, url: url.to_string(), snippet, age_seconds: date_to_age_seconds(published_date.as_deref()), published_date });
    }
    if !results.is_empty() && sources.is_empty() {
        return keenable_malformed("no result has a URL");
    }
    sources.truncate(max_results);
    Ok(sources)
}

pub(super) async fn keenable_at(p: &SearchParams, api_key: Option<String>, search_url: &str, public_url: &str) -> Result<SearchResponse, SearchError> {
    let n = clamp_num(num_results(p), KEENABLE_DEFAULT_NUM_RESULTS, KEENABLE_MAX_NUM_RESULTS);
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let body = build_keenable_request_body(&p.query, num_results(p), p.recency.as_deref(), now_ms);
    let endpoint = if api_key.is_some() { search_url } else { public_url };
    let mut req = client().post(endpoint).header("Content-Type", "application/json").header("X-Keenable-Title", KEENABLE_APP_TITLE);
    if let Some(key) = &api_key {
        req = req.header("X-API-Key", key);
    }
    let (status, text, _) = send(p, req.body(body.to_string())).await?;
    if !(200..300).contains(&status) {
        if let Some(c) = classify_http_error("keenable", status, &text) {
            return Err(c);
        }
        let mut message = text.trim().to_string();
        if message.is_empty() {
            message = reqwest::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or_default().to_string();
        } else if let Some(m) = serde_json::from_str::<Value>(&text).ok().as_ref().and_then(keenable_error_message) {
            message = m;
        }
        return Err(SearchError::provider("keenable", format!("Keenable API error ({status}): {}", bound_error_message(&message)), Some(status)));
    }
    let payload: Value = serde_json::from_str(&text).map_err(|e| SearchError::plain(format!("JSON Parse error: {e}")))?;
    let sources = parse_keenable_response(&payload, n)?;
    Ok(SearchResponse { provider: "keenable".into(), sources, auth_mode: api_key.map(|_| "api_key".into()), ..SearchResponse::default() })
}

pub async fn keenable(p: &SearchParams) -> Result<SearchResponse, SearchError> {
    keenable_at(p, env_key("KEENABLE_API_KEY"), KEENABLE_SEARCH_URL, KEENABLE_PUBLIC_SEARCH_URL).await
}

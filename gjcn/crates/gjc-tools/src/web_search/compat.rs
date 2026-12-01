//! `openai-compatible` 공급자(원본 `providers/openai-compatible.ts`, `text-citations.ts`): 활성 모델의 주소와 자격으로
//! `/responses`(없으면 `/chat/completions`)에 웹 검색 도구를 붙여 보내고, 인용을 결과로 삼는다.

use futures::StreamExt as _;
use serde_json::{Map, Value, json};

use super::providers::{LLM_TIMEOUT_MS, classify_http_error, client, limited, net_error};
use super::{Citation, SearchError, SearchParams, SearchResponse, Source};

type Obj = Map<String, Value>;
const ID: &str = "openai-compatible";

fn malformed<T>(detail: &str) -> Result<T, SearchError> {
    Err(SearchError::provider(ID, format!("OpenAI-compatible web search returned malformed response body ({detail})"), Some(502)))
}

fn is_present(v: Option<&Value>) -> bool {
    v.is_some_and(|v| !v.is_null())
}

/// JS `optionalArray`: 없으면 빈 배열, 배열이 아니면 형식 오류.
fn optional_array(v: Option<&Value>, detail: &str) -> Result<Vec<Value>, SearchError> {
    match v {
        None => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(_) => malformed(detail),
    }
}

fn normalize_body(value: &Value) -> Result<Obj, SearchError> {
    let Some(obj) = value.as_object() else { return malformed("expected a JSON object") };
    let output = optional_array(obj.get("output"), "output must be an array")?;
    let choices = optional_array(obj.get("choices"), "choices must be an array")?;
    for item in &output {
        let Some(item) = item.as_object() else { continue };
        for content in optional_array(item.get("content"), "output content must be an array")? {
            if let Some(c) = content.as_object() {
                optional_array(c.get("annotations"), "output annotations must be an array")?;
            }
        }
    }
    for choice in &choices {
        let Some(message) = choice.as_object().and_then(|c| c.get("message")).and_then(Value::as_object) else { continue };
        optional_array(message.get("annotations"), "choice annotations must be an array")?;
    }
    let mut out = obj.clone();
    out.insert("output".into(), Value::Array(output));
    out.insert("choices".into(), Value::Array(choices));
    Ok(out)
}

fn parse_json_object(text: &str) -> Result<Obj, SearchError> {
    let value: Value = if text.is_empty() {
        json!({})
    } else {
        serde_json::from_str(text).map_err(|_| SearchError::provider(ID, "OpenAI-compatible web search returned invalid JSON", Some(502)))?
    };
    match value {
        Value::Object(o) => Ok(o),
        _ => malformed("expected a JSON object"),
    }
}

/// 선택지 0번(`index === 0`, 또는 `index`가 없고 첫째).
fn first_choice(choices: &[Value]) -> Option<&Value> {
    choices.iter().enumerate().find(|(i, c)| c.as_object().is_some_and(|o| o.get("index").and_then(Value::as_i64) == Some(0) || (o.get("index").is_none() && *i == 0))).map(|(_, c)| c)
}

fn validate_json_success(value: Obj, chat: bool) -> Result<Obj, SearchError> {
    let json = normalize_body(&Value::Object(value))?;
    if is_present(json.get("error")) {
        return malformed("unsuccessful response");
    }
    let choices = json.get("choices").and_then(Value::as_array).cloned().unwrap_or_default();
    if chat {
        if let Some(c) = first_choice(&choices).and_then(Value::as_object)
            && let Some(f) = c.get("finish_reason")
            && f.as_str() != Some("stop")
        {
            return malformed("unsuccessful choice completion");
        }
        return Ok(json);
    }
    if json.get("status").is_some_and(|s| s.as_str() != Some("completed")) || is_present(json.get("incomplete_details")) {
        return malformed("unsuccessful response");
    }
    for item in json.get("output").and_then(Value::as_array).into_iter().flatten() {
        if item.as_object().is_some_and(|o| o.get("status").is_some_and(|s| s.as_str() != Some("completed"))) {
            return malformed("unsuccessful output item");
        }
    }
    Ok(json)
}

fn failed_stream_event(t: Option<&str>) -> bool {
    matches!(t, Some("error" | "response.failed" | "response.incomplete"))
}

async fn read_stream_body(response: reqwest::Response, chat: bool) -> Result<Obj, SearchError> {
    let mut parser = gjc_ai::sse::SseParser::new();
    let mut stream = response.bytes_stream();
    let mut state = StreamState::default();
    'read: loop {
        let (batch, ended) = match stream.next().await {
            Some(Ok(chunk)) => (parser.push(&chunk), false),
            Some(Err(_)) => return malformed("invalid event stream"),
            None => (parser.finish(), true),
        };
        for ev in batch {
            match state.handle(&ev, chat)? {
                Flow::Continue => {}
                Flow::Stop => break 'read,
                Flow::Done(body) => return Ok(body),
            }
        }
        if parser.error().is_some() {
            return malformed("invalid event stream");
        }
        if ended {
            break;
        }
    }
    if !chat || !state.completed {
        return malformed("stream ended before successful completion");
    }
    let mut message = Obj::new();
    message.insert("content".into(), Value::String(state.chunks.concat()));
    message.insert("annotations".into(), Value::Array(state.annotations));
    let mut out = Obj::new();
    if let Some(id) = state.id {
        out.insert("id".into(), Value::String(id));
    }
    if let Some(u) = state.tool_usage {
        out.insert("tool_usage".into(), u);
    }
    out.insert("choices".into(), json!([{ "message": Value::Object(message) }]));
    Ok(out)
}

enum Flow {
    Continue,
    /// `[DONE]`: 더 읽지 않는다.
    Stop,
    /// 응답이 완성됐다.
    Done(Obj),
}

#[derive(Default)]
struct StreamState {
    output_items: Vec<(i64, Value)>,
    chunks: Vec<String>,
    annotations: Vec<Value>,
    id: Option<String>,
    tool_usage: Option<Value>,
    completed: bool,
}

impl StreamState {
    /// 이벤트 하나를 처리한다.
    fn handle(&mut self, event: &gjc_ai::sse::SseEvent, chat: bool) -> Result<Flow, SearchError> {
        if failed_stream_event(event.event.as_deref()) {
            return malformed("unsuccessful stream event");
        }
        if event.data == "[DONE]" {
            return Ok(Flow::Stop);
        }
        if event.data.is_empty() {
            return Ok(Flow::Continue);
        }
        let json = parse_json_object(&event.data)?;
        if failed_stream_event(json.get("type").and_then(Value::as_str)) || is_present(json.get("error")) {
            return malformed("unsuccessful stream event");
        }
        if !chat {
            let t = json.get("type").and_then(Value::as_str).or(event.event.as_deref());
            if t == Some("response.output_item.done") {
                let index = json.get("output_index").and_then(Value::as_i64).filter(|i| *i >= 0);
                let item = json.get("item").filter(|i| i.as_object().is_some_and(|o| o.get("type").is_some_and(Value::is_string)));
                let (Some(index), Some(item)) = (index, item) else { return malformed("invalid completed output item") };
                let o = item.as_object().cloned().unwrap_or_default();
                let status_bad = o.get("status").is_some_and(|s| s.as_str() != Some("completed"));
                let kind = o.get("type").and_then(Value::as_str);
                if status_bad || (matches!(kind, Some("message" | "web_search_call")) && o.get("status").and_then(Value::as_str) != Some("completed")) {
                    return malformed("unsuccessful output item");
                }
                normalize_body(&json!({ "output": [item] }))?;
                self.output_items.retain(|(i, _)| *i != index);
                self.output_items.push((index, item.clone()));
                return Ok(Flow::Continue);
            }
            if t != Some("response.completed") && t != Some("response.done") {
                return Ok(Flow::Continue);
            }
            let snapshot = json.get("response").and_then(Value::as_object);
            let ok = snapshot.is_some_and(|s| s.get("status").and_then(Value::as_str) == Some("completed") && !is_present(s.get("error")) && !is_present(s.get("incomplete_details")));
            let Some(snapshot) = snapshot.filter(|_| ok) else { return malformed("missing successful response snapshot") };
            let output = optional_array(snapshot.get("output"), "output must be an array")?;
            for item in &output {
                if item.as_object().is_some_and(|o| o.get("status").is_some_and(|s| s.as_str() != Some("completed"))) {
                    return malformed("unsuccessful output item");
                }
            }
            let output = if output.is_empty() {
                let mut items = self.output_items.clone();
                items.sort_by_key(|(i, _)| *i);
                items.into_iter().map(|(_, v)| v).collect()
            } else {
                output
            };
            let mut merged = snapshot.clone();
            merged.insert("output".into(), Value::Array(output));
            return normalize_body(&Value::Object(merged)).map(Flow::Done);
        }
        if let Some(id) = json.get("id").and_then(Value::as_str) {
            self.id = Some(id.to_string());
        }
        let mut probe = Obj::new();
        if let Some(t) = json.get("tool_usage") {
            probe.insert("tool_usage".into(), t.clone());
        }
        if web_search_performed(&probe) {
            self.tool_usage = json.get("tool_usage").cloned();
        }
        let choices = optional_array(json.get("choices"), "choices must be an array")?;
        let Some(choice) = first_choice(&choices).and_then(Value::as_object) else { return Ok(Flow::Continue) };
        if choice.get("delta").is_some_and(|d| !d.is_object()) {
            return malformed("invalid choice delta");
        }
        let delta = choice.get("delta").and_then(Value::as_object);
        if let Some(content) = delta.and_then(|d| d.get("content")).filter(|c| !c.is_null()) {
            let Some(text) = content.as_str() else { return malformed("invalid choice content") };
            if self.completed && !text.is_empty() {
                return malformed("content after completion");
            }
            self.chunks.push(text.to_string());
        }
        for a in optional_array(delta.and_then(|d| d.get("annotations")), "choice annotations must be an array")? {
            self.annotations.push(a);
        }
        if let Some(f) = choice.get("finish_reason").filter(|f| !f.is_null()) {
            if f.as_str() != Some("stop") {
                return malformed("unsuccessful choice completion");
            }
            self.completed = true;
        }
        Ok(Flow::Continue)
    }
}

/// 검색이 실제로 돌았다는 독립 증거가 있는가(원본 `webSearchPerformed`).
fn web_search_performed(json: &Obj) -> bool {
    if json.get("output").and_then(Value::as_array).is_some_and(|o| o.iter().any(|i| i.get("type").and_then(Value::as_str) == Some("web_search_call"))) {
        return true;
    }
    json.get("tool_usage").and_then(|t| t.get("web_search")).and_then(|w| w.get("num_requests")).and_then(Value::as_f64).is_some_and(|n| n > 0.0)
}

fn endpoint(base: &str, chat: bool) -> String {
    let base = base.trim_end_matches('/');
    if chat { format!("{base}/chat/completions") } else { format!("{base}/responses") }
}

fn text_from_response(json: &Obj) -> Result<Option<String>, SearchError> {
    if let Some(t) = json.get("output_text").and_then(Value::as_str) {
        return Ok(Some(t.to_string()));
    }
    let mut chunks: Vec<String> = Vec::new();
    for item in optional_array(json.get("output"), "output must be an array")? {
        let Some(item) = item.as_object() else { continue };
        for content in optional_array(item.get("content"), "output content must be an array")? {
            if let Some(t) = content.get("text").and_then(Value::as_str).filter(|_| content.is_object()) {
                chunks.push(t.to_string());
            }
        }
    }
    let choices = optional_array(json.get("choices"), "choices must be an array")?;
    if let Some(t) = choices.first().and_then(|c| c.get("message")).and_then(|m| m.get("content")).and_then(Value::as_str) {
        chunks.push(t.to_string());
    }
    let joined = chunks.join("\n");
    Ok(Some(joined).filter(|j| !j.is_empty()))
}

fn push_citation(out: &mut Vec<Citation>, url: Option<&Value>, title: Option<&Value>, text: Option<&Value>) {
    let Some(url) = url.and_then(Value::as_str).filter(|u| !u.is_empty()) else { return };
    out.push(Citation { url: url.to_string(), title: title.and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(url).to_string(), cited_text: text.and_then(Value::as_str).map(str::to_string) });
}

/// JS `a ?? b`: null·없음이면 다음 값.
fn coalesce<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values.iter().copied().flatten().find(|v| !v.is_null())
}

fn collect_annotations(annotations: Option<&Value>, out: &mut Vec<Citation>) {
    let Some(list) = annotations.and_then(Value::as_array) else { return };
    for a in list {
        let Some(ann) = a.as_object().filter(|o| o.get("type").and_then(Value::as_str) == Some("url_citation")) else { continue };
        let cite = ann.get("url_citation").and_then(Value::as_object).unwrap_or(ann);
        push_citation(out, coalesce(&[cite.get("url"), cite.get("uri")]), cite.get("title"), coalesce(&[cite.get("text"), cite.get("quote"), ann.get("text")]));
    }
}

fn parse_citations(json: &Obj) -> Result<Vec<Citation>, SearchError> {
    let mut citations = Vec::new();
    for item in optional_array(json.get("output"), "output must be an array")? {
        let Some(item) = item.as_object() else { continue };
        for content in optional_array(item.get("content"), "output content must be an array")? {
            if let Some(c) = content.as_object() {
                collect_annotations(c.get("annotations"), &mut citations);
            }
        }
    }
    for choice in optional_array(json.get("choices"), "choices must be an array")? {
        if let Some(m) = choice.get("message").and_then(Value::as_object) {
            collect_annotations(m.get("annotations"), &mut citations);
        }
    }
    let mut seen = std::collections::HashSet::new();
    citations.retain(|c| seen.insert(c.url.clone()));
    Ok(citations)
}

/// JS `JSON.stringify`처럼 정수 값은 소수점 없이 낸다.
fn js_number(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 1e15 { json!(v as i64) } else { json!(v) }
}

pub async fn search(p: &SearchParams) -> Result<SearchResponse, SearchError> {
    let Some(ctx) = &p.model else { return Err(SearchError::provider(ID, "OpenAI-compatible web search requires active model context", Some(400))) };
    if ctx.api != "openai-responses" && ctx.api != "openai-completions" {
        return Err(SearchError::provider(ID, format!("OpenAI-compatible web search does not support {}", ctx.api), Some(400)));
    }
    let mut headers: Vec<(String, String)> = ctx.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let has = |h: &[(String, String)], name: &str| h.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
    if let Some(key) = ctx.api_key.as_deref().filter(|k| !k.is_empty())
        && !has(&headers, "authorization")
    {
        headers.push(("Authorization".into(), format!("Bearer {key}")));
    }
    if !has(&headers, "authorization") {
        return Err(SearchError::provider(ID, format!("No credentials for {}", ctx.provider), Some(401)));
    }
    if !has(&headers, "content-type") {
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    let model = ctx.wire_model_id.clone().unwrap_or_else(|| ctx.model_id.clone());
    let messages = json!([{ "role": "system", "content": p.system_prompt }, { "role": "user", "content": p.query }]);
    let mut responses_body = json!({ "model": model, "stream": true, "input": messages, "tools": [{ "type": "web_search" }] });
    let mut chat_body = json!({ "model": model, "stream": true, "messages": messages, "web_search_options": {} });
    if let Some(t) = p.temperature {
        responses_body["temperature"] = js_number(t);
        chat_body["temperature"] = js_number(t);
    }
    if let Some(m) = p.max_output_tokens {
        responses_body["max_output_tokens"] = js_number(m);
        chat_body["max_tokens"] = js_number(m);
    }
    let post = |chat: bool, body: &Value| {
        let mut req = client().post(endpoint(&ctx.base_url, chat));
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req.body(body.to_string()).send()
    };
    let (json, chat) = limited(p, LLM_TIMEOUT_MS, async {
        let mut response = post(false, &responses_body).await.map_err(|e| net_error(&e))?;
        let chat = matches!(response.status().as_u16(), 404 | 405);
        if chat {
            drop(response);
            response = post(true, &chat_body).await.map_err(|e| net_error(&e))?;
        }
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let text = response.text().await.map_err(|e| net_error(&e))?;
            if let Some(c) = classify_http_error(ID, status, &text) {
                return Err(c);
            }
            return Err(SearchError::provider(ID, format!("OpenAI-compatible web search error ({status}): {text}"), Some(status)));
        }
        let streaming = response.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/event-stream"));
        let json = if streaming {
            read_stream_body(response, chat).await?
        } else {
            let text = response.text().await.map_err(|e| net_error(&e))?;
            validate_json_success(parse_json_object(&text)?, chat)?
        };
        Ok((json, chat))
    })
    .await?;
    let _ = chat;
    let citations = parse_citations(&json)?;
    let answer = text_from_response(&json)?;
    let limit = p.limit.or(p.num_search_results).unwrap_or(10.0).max(0.0) as usize;
    let mut sources: Vec<Source> = citations.iter().take(limit).map(|c| Source { title: if c.title.is_empty() { c.url.clone() } else { c.title.clone() }, url: c.url.clone(), snippet: c.cited_text.clone(), ..Source::default() }).collect();
    let searched = web_search_performed(&json);
    if sources.is_empty()
        && searched
        && let Some(a) = answer.as_deref().filter(|a| !a.is_empty())
    {
        sources = extract_text_sources(a).into_iter().take(limit).collect();
    }
    if sources.is_empty() && !searched {
        return Err(SearchError::provider(ID, "OpenAI-compatible web search returned no citations", Some(424)));
    }
    Ok(SearchResponse {
        provider: ID.into(),
        answer,
        sources,
        citations: (!citations.is_empty()).then_some(citations),
        model: Some(model),
        request_id: json.get("id").and_then(Value::as_str).map(str::to_string),
        auth_mode: Some("api-key".into()),
    })
}

// ---------- 본문 속 인용 복원(`text-citations.ts`) ----------

fn count(text: &str, c: char) -> usize {
    text.chars().filter(|x| *x == c).count()
}

fn normalize_extracted_url(candidate: &str) -> Option<String> {
    let mut url = candidate.trim().to_string();
    while let Some(last) = url.chars().last() {
        let strip = matches!(last, '.' | ',' | '!' | '?' | ';' | ':' | '\'' | '"')
            || (last == ')' && count(&url, ')') > count(&url, '('))
            || (last == ']' && count(&url, ']') > count(&url, '['))
            || (last == '}' && count(&url, '}') > count(&url, '{'));
        if !strip {
            break;
        }
        url.pop();
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    reqwest::Url::parse(&url).ok().map(|u| u.to_string())
}

fn markdown_link_url_end(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in chars.iter().enumerate().skip(open) {
        match c {
            '\n' => return None,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn add_source(sources: &mut Vec<Source>, s: Source) {
    if !sources.iter().any(|e| e.url == s.url) {
        sources.push(s);
    }
}

fn extract_text_sources(text: &str) -> Vec<Source> {
    let chars: Vec<char> = text.chars().collect();
    let mut sources = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '[' {
            i += 1;
            continue;
        }
        let Some(title_end) = chars.iter().skip(i + 1).position(|c| *c == ']').map(|p| p + i + 1) else {
            i += 1;
            continue;
        };
        if chars.get(title_end + 1) != Some(&'(') {
            i += 1;
            continue;
        }
        let Some(url_end) = markdown_link_url_end(&chars, title_end + 1) else {
            i += 1;
            continue;
        };
        let title: String = chars[i + 1..title_end].iter().collect::<String>().trim().to_string();
        let raw: String = chars[title_end + 2..url_end].iter().collect();
        if let Some(url) = normalize_extracted_url(&raw) {
            add_source(&mut sources, Source { title: if title.is_empty() { url.clone() } else { title }, url, ..Source::default() });
        }
        i = url_end + 1;
    }
    if let Ok(re) = regex::Regex::new(r"https?://\S+") {
        for m in re.find_iter(text) {
            if let Some(url) = normalize_extracted_url(m.as_str()) {
                add_source(&mut sources, Source { title: url.clone(), url, ..Source::default() });
            }
        }
    }
    sources
}

//! 암묵 로컬 모델 디스커버리(ollama·llama.cpp·lm-studio·omlx). 원본 `coding-agent/src/config/model-registry.ts`
//! `#addImplicitDiscoverableProviders`(3993), `#discoverOllamaModels`(5604), `#discoverLlamaCppModels`(5690).
//!
//! 시간 제한은 원본과 같다: ollama `/api/tags` 250ms·`/api/show` 150ms, llama.cpp `/models` 250ms·`/props` 150ms,
//! 응답 상한 1,000,000바이트. lm-studio·omlx의 OpenAI `/models` 목록(10s)은 `configured_discovery`가
//! `discover_models_list`로 처리한다. `models.db` 캐시 읽기·쓰기는 `configured_discovery::refresh`가
//! `model_manager`에 위임한다 — 이 파일은 네트워크 조회로 원본 모양의 모델 객체만 만든다.
//!
//! 미구현: https·원격 엔드포인트(평문 HTTP만), `referenceModel`(번들 모델에서 비용·입력·reasoning을 빌리는 일)과
//! 엔드포인트가 알리는 reasoning effort, vllm·sglang·opencodex·devin 등 설정이 있어야 켜지는 디스커버리,
//! 저장 자격이 있는 암묵 공급자의 출처 증거(재사용 불가로 둔다, `configured_discovery::implicit_input`).

use crate::model_json::{ModelObj, num};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const MAX_RESPONSE_BYTES: usize = 1_000_000;
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const TAGS_TIMEOUT: Duration = Duration::from_millis(250);
const DETAIL_TIMEOUT: Duration = Duration::from_millis(150);

/// `scheme://host[:port]` 와 경로.
struct Url {
    scheme: String,
    host: String,
    path: String,
}

fn parse_url(raw: &str) -> Option<Url> {
    let (scheme, rest) = raw.trim().split_once("://")?;
    let (host, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if host.is_empty() {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    Some(Url { scheme: scheme.to_lowercase(), host: host.to_lowercase(), path: path.to_string() })
}

fn is_loopback_host(host: &str) -> bool {
    let name = host.rsplit_once(':').filter(|(h, p)| !h.ends_with(']') || p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name == "localhost" || name == "::1" || name.starts_with("127.")
}

/// 원본 `resolveLoopbackOpenAIBaseUrl`.
pub(crate) fn loopback_base_url(value: Option<String>, fallback: &str) -> String {
    let candidate = value.map(|v| v.trim().to_string()).unwrap_or_default();
    match parse_url(&candidate) {
        Some(u) if (u.scheme == "http" || u.scheme == "https") && is_loopback_host(&u.host) => candidate,
        _ => fallback.to_string(),
    }
}

fn trim_slashes(path: &str) -> &str {
    path.trim_end_matches('/')
}

/// `#normalizeLlamaCppBaseUrl`.
pub(crate) fn llama_base(raw: &str) -> String {
    match parse_url(raw) {
        Some(u) => format!("{}://{}{}", u.scheme, u.host, trim_slashes(&u.path)),
        None => raw.to_string(),
    }
}

/// `#toLlamaCppNativeBaseUrl`.
pub(crate) fn llama_native_base(base: &str) -> String {
    match parse_url(base) {
        Some(u) => {
            let p = trim_slashes(&u.path);
            let p = p.strip_suffix("/v1").unwrap_or(p);
            format!("{}://{}{}", u.scheme, u.host, p)
        }
        None => base.strip_suffix("/v1").unwrap_or(base).to_string(),
    }
}

/// `#normalizeOllamaBaseUrl`.
pub(crate) fn ollama_base(raw: &str) -> String {
    match parse_url(raw) {
        Some(u) => format!("{}://{}", u.scheme, u.host),
        None => "http://127.0.0.1:11434".to_string(),
    }
}

fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = body.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&body[..eol]).ok()?.split(';').next()?.trim(), 16).ok()?;
        body = &body[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
        if out.len() > MAX_RESPONSE_BYTES {
            return None;
        }
    }
}

/// 평문 HTTP/1.1 요청 하나. `auth`가 있으면 `Authorization: Bearer`를 단다. 전체 소요 시간이 `timeout`을 넘으면 포기한다.
/// 2xx일 때만 JSON 본문을 돌려준다.
fn request_json(method: &str, url: &str, body: Option<&Value>, auth: Option<&str>, timeout: Duration) -> Option<Value> {
    let u = parse_url(url)?;
    if u.scheme != "http" {
        return None;
    }
    let deadline = Instant::now() + timeout;
    let has_port = if u.host.starts_with('[') { u.host.contains("]:") } else { u.host.contains(':') };
    let host_port = if has_port { u.host.clone() } else { format!("{}:80", u.host) };
    let addr = host_port.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let payload = body.map(Value::to_string);
    let mut req = format!("{method} {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n", if u.path.is_empty() { "/" } else { &u.path }, u.host);
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: Bearer {a}\r\n"));
    }
    if let Some(p) = &payload {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", p.len()));
    }
    req.push_str("\r\n");
    if let Some(p) = &payload {
        req.push_str(p);
    }
    stream.set_write_timeout(Some(timeout)).ok()?;
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok()?;
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_RESPONSE_BYTES + 8192 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.lines();
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let chunked = lines.any(|l| l.to_lowercase().replace(' ', "") == "transfer-encoding:chunked");
    let body = &raw[split + 4..];
    let body = if chunked { decode_chunked(body)? } else { body.to_vec() };
    if body.len() > MAX_RESPONSE_BYTES {
        return None;
    }
    serde_json::from_slice(&body).ok()
}

/// `toPositiveNumberOrUndefined`: 양수 유한 수 또는 숫자 문자열.
fn positive(v: &Value) -> Option<u64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (n.is_finite() && n > 0.0).then_some(n as u64)
}

fn ollama_context(payload: &Value) -> Option<u64> {
    if let Some(info) = payload.get("model_info").and_then(Value::as_object) {
        for (k, v) in info {
            if (k == "context_length" || k.ends_with(".context_length"))
                && let Some(n) = positive(v)
            {
                return Some(n);
            }
        }
    }
    let params = payload.get("parameters")?.as_str()?;
    params.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        if it.next() != Some("num_ctx") {
            return None;
        }
        let n = it.next()?;
        if it.next().is_some() || !n.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        n.parse::<u64>().ok().filter(|n| *n > 0)
    })
}

/// JS truthiness: `item.model || item.name` 같은 `||` 판정과 같다(null·false·0·""·NaN이 거짓).
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn zero_cost() -> Value {
    json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0})
}

/// 원본 `#discoverOllamaModels`(5604): `/api/tags` → 모델마다 `/api/show`로 능력·컨텍스트를 채운다.
/// 태그 조회가 실패하면 `None`(원본의 throw), 성공이면(빈 목록 포함) 원본 객체 키 순서의 모델 목록.
/// `auth`는 풀린 Bearer 키다(자격 없는 공급자는 보내지 않는다). thinking 추론은 `normalize_model_list`의
/// `enrich_model_thinking`이 한다(원본도 `enrichModelThinking` 후 관리자로 넘긴다).
pub fn ollama_model_objs(base: &str, auth: Option<&str>) -> Option<Vec<ModelObj>> {
    let endpoint = ollama_base(base);
    let tags = request_json("GET", &format!("{endpoint}/api/tags"), None, auth, TAGS_TIMEOUT)?;
    let mut out = Vec::new();
    for item in tags.get("models").and_then(Value::as_array).into_iter().flatten() {
        // 원본 `item.model || item.name`, `item.name || id`.
        let Some(id) = item.get("model").filter(|v| truthy(v)).or_else(|| item.get("name").filter(|v| truthy(v))) else { continue };
        let name = item.get("name").filter(|v| truthy(v)).cloned().unwrap_or_else(|| id.clone());
        let (mut reasoning, mut images, mut ctx) = (false, false, None);
        if let Some(show) = request_json("POST", &format!("{endpoint}/api/show"), Some(&json!({"model": id})), auth, DETAIL_TIMEOUT).filter(Value::is_object) {
            ctx = ollama_context(&show);
            let caps = show.get("capabilities");
            let has = |k: &str| match caps {
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).any(|c| c.eq_ignore_ascii_case(k)),
                Some(Value::Object(o)) => o.get(k).and_then(Value::as_bool) == Some(true),
                _ => false,
            };
            reasoning = has("thinking");
            images = has("vision") || has("image");
        }
        let window = ctx.unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let mut m = ModelObj::new();
        m.insert("id".into(), id.clone());
        m.insert("name".into(), name);
        m.insert("api".into(), Value::from("openai-responses"));
        m.insert("provider".into(), Value::from("ollama"));
        m.insert("baseUrl".into(), Value::from(format!("{endpoint}/v1")));
        m.insert("reasoning".into(), Value::Bool(reasoning));
        m.insert("input".into(), if images { json!(["text", "image"]) } else { json!(["text"]) });
        m.insert("cost".into(), zero_cost());
        m.insert("contextWindow".into(), num(window as f64));
        m.insert("maxTokens".into(), num(ctx.map_or(8192, |c| c.min(8192)) as f64));
        out.push(m);
    }
    Some(out)
}

/// 원본 `#discoverLlamaCppModels`(5690): `/models`와 `/props`를 동시에 조회한다(원본 `Promise.all`).
/// 목록 조회가 실패하면 `None`, 성공이면(빈 목록 포함) 원본 객체 키 순서의 모델 목록.
pub fn llama_cpp_model_objs(base: &str, auth: Option<&str>) -> Option<Vec<ModelObj>> {
    let base = llama_base(base);
    let models_url = format!("{base}/models");
    let props_url = format!("{}/props", llama_native_base(&base));
    let (list, props) = std::thread::scope(|s| {
        let h = s.spawn(|| request_json("GET", &models_url, None, auth, TAGS_TIMEOUT));
        let props = request_json("GET", &props_url, None, auth, DETAIL_TIMEOUT).filter(Value::is_object);
        (h.join().ok().flatten(), props)
    });
    let list = list?;
    let ctx = props.as_ref().and_then(|p| p.get("default_generation_settings").and_then(|g| g.get("n_ctx")).and_then(positive).or_else(|| p.get("n_ctx").and_then(positive)));
    let images = props.as_ref().and_then(|p| p.get("modalities")).filter(|m| m.is_object()).is_some_and(|m| m.get("vision").and_then(Value::as_bool) == Some(true));
    let window = ctx.unwrap_or(DEFAULT_CONTEXT_WINDOW);
    let mut out = Vec::new();
    for item in list.get("data").and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = item.get("id").filter(|v| truthy(v)) else { continue };
        let mut m = ModelObj::new();
        m.insert("id".into(), id.clone());
        m.insert("name".into(), id.clone());
        m.insert("api".into(), Value::from("openai-responses"));
        m.insert("provider".into(), Value::from("llama.cpp"));
        m.insert("baseUrl".into(), Value::from(base.clone()));
        m.insert("reasoning".into(), Value::Bool(false));
        m.insert("input".into(), if images { json!(["text", "image"]) } else { json!(["text"]) });
        m.insert("cost".into(), zero_cost());
        m.insert("contextWindow".into(), num(window as f64));
        m.insert("maxTokens".into(), num(window.min(8192) as f64));
        m.insert("compat".into(), json!({"supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": false}));
        out.push(m);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// 경로별로 정해진 응답을 주는 가짜 서버. `(메서드 경로, 상태, 본문, chunked 여부)`.
    fn fake_server(routes: Vec<(&'static str, u16, String, bool)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line: Vec<&str> = req.lines().next().unwrap_or("").split_whitespace().collect();
                let key = format!("{} {}", line.first().unwrap_or(&""), line.get(1).unwrap_or(&""));
                let (status, body, chunked) = routes.iter().find(|r| r.0 == key).map_or((404, String::new(), false), |r| (r.1, r.2.clone(), r.3));
                let resp = if chunked {
                    let (a, b) = body.split_at(body.len() / 2);
                    format!("HTTP/1.1 {status} X\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len())
                } else {
                    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn llama_cpp는_모델_목록과_props의_n_ctx를_쓴다() {
        let url = fake_server(vec![
            ("GET /models", 200, r#"{"data":[{"id":"/m/q.gguf"},{"id":""}]}"#.into(), false),
            ("GET /props", 200, r#"{"default_generation_settings":{"n_ctx":4096},"modalities":{"vision":true}}"#.into(), true),
        ]);
        let got = llama_cpp_model_objs(&url, None).unwrap();
        assert_eq!(got.len(), 1);
        let m = &got[0];
        assert_eq!(m["provider"], json!("llama.cpp"));
        assert_eq!(m["id"], json!("/m/q.gguf"));
        assert_eq!((m["contextWindow"].as_u64(), m["maxTokens"].as_u64()), (Some(4096), Some(4096)));
        assert_eq!(m["input"], json!(["text", "image"]));
        assert_eq!(m["api"], json!("openai-responses"));
        assert_eq!(m["compat"]["supportsReasoningEffort"], json!(false));
        assert_eq!(m["baseUrl"], json!(url));
    }

    #[test]
    fn llama_cpp_props가_없으면_기본_컨텍스트다() {
        let url = fake_server(vec![("GET /models", 200, r#"{"data":[{"id":"a"}]}"#.into(), false)]);
        let m = &llama_cpp_model_objs(&url, None).unwrap()[0];
        assert_eq!((m["contextWindow"].as_u64(), m["maxTokens"].as_u64()), (Some(128_000), Some(8_192)));
        assert_eq!(m["input"], json!(["text"]));
    }

    #[test]
    fn 목록_요청이_실패하면_디스커버리는_없던_일이다() {
        let url = fake_server(vec![("GET /models", 500, "{}".into(), false)]);
        assert!(llama_cpp_model_objs(&url, None).is_none());
        assert!(llama_cpp_model_objs("http://127.0.0.1:1", None).is_none());
    }

    #[test]
    fn ollama는_show로_능력과_컨텍스트를_채운다() {
        let url = fake_server(vec![
            ("GET /api/tags", 200, r#"{"models":[{"name":"qwen:7b","model":"qwen:7b"},{"name":"plain"}]}"#.into(), false),
            ("POST /api/show", 200, r#"{"model_info":{"llama.context_length":8192},"capabilities":["thinking","vision"]}"#.into(), false),
        ]);
        let got = ollama_model_objs(&url, None).unwrap();
        assert_eq!(got.len(), 2);
        let m = &got[0];
        assert_eq!((m["contextWindow"].as_u64(), m["maxTokens"].as_u64()), (Some(8_192), Some(8_192)));
        assert_eq!(m["reasoning"], json!(true));
        assert_eq!(m["input"], json!(["text", "image"]));
        assert_eq!(m["baseUrl"], json!(format!("{url}/v1")));
        // `name`이 없으면 `model`이 이름과 id 모두가 된다.
        assert_eq!(got[1]["id"], json!("plain"));
        assert_eq!(got[1]["name"], json!("plain"));
    }

    #[test]
    fn ollama_num_ctx_매개변수도_읽는다() {
        let p = json!({"parameters": "stop \"x\"\nnum_ctx                 4096\n"});
        assert_eq!(ollama_context(&p), Some(4096));
        assert_eq!(ollama_context(&json!({"parameters": "num_ctx 12x"})), None);
    }

    #[test]
    fn 기본_주소_정규화는_원본과_같다() {
        assert_eq!(llama_native_base("http://h:8080/v1"), "http://h:8080");
        assert_eq!(ollama_base("http://h:1/x/y"), "http://h:1");
        assert_eq!(loopback_base_url(Some("http://evil.example/v1".into()), "http://127.0.0.1:8080/v1"), "http://127.0.0.1:8080/v1");
        assert_eq!(loopback_base_url(Some("http://localhost:9/v1".into()), "d"), "http://localhost:9/v1");
    }
}

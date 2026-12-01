//! read의 URL 입력. 원본 `tools/fetch.ts`(`parseReadUrlTarget`·`renderUrl`·`executeReadUrl`·캐시)와 `web/scrapers/types.ts`(`loadPage`).
//!
//! 구현한 범위: 선택자 해석, 공개 URL 검사(`read_url_guard.rs`), 리다이렉트마다 검사하는 페이지 가져오기, raw/JSON/텍스트/HTML 분기,
//! 문서·ipynb 변환(`read_doc.rs`), 출력 마무리, 페이지 캐시와 줄 선택자 쪽(`#buildInMemoryTextResult`).
//! 구현하지 않은 범위(원본과 다르다): 사이트별 전용 처리(GitHub·Wikipedia·Reddit 등 `getSpecialHandlers`), 마크다운 대체본 탐색(`<link rel=alternate>`·`.md` 접미·
//! llms.txt·콘텐츠 협상), RSS/Atom 변환, 이미지 인라인, PDF 추출(원본은 네이티브 `pdf_inspector`), `web.insaneFallback`.
//! HTML→마크다운은 원본이 네이티브 `html-to-markdown-rs`를 쓰는데 같은 변환기가 없어 `read_html.rs`의 turndown 규칙 이식판을 쓴다(출력이 세부에서 다를 수 있다).

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use gjc_core::{ToolError, ToolResult, UserContentBlock};
use reqwest::Url;
use serde_json::{Map, Value, json};

use super::read_mem::{MemOpts, Source, build_text};
use super::read_url_guard::{PublicUrl, validate_public_http_url};
use super::DisplayMode;
use crate::meta::{Direction as MetaDirection, ResultBuilder, TruncationOptions};
use crate::prompt_text::wrap_untrusted_content;
use crate::trunc::{By, DEFAULT_MAX_BYTES, TruncationResult, truncate_head, truncate_middle, truncate_tail, MiddleBudget};
use crate::truncate::Direction;

const FETCH_DEFAULT_MAX_LINES: usize = 300;
const MAX_OUTPUT_CHARS: usize = 500_000;
const MAX_BYTES: usize = 50 * 1024 * 1024;
const READ_URL_CACHE_MAX_KEYS: usize = 64;
const USER_AGENTS: [&str; 3] = [
    "curl/8.0",
    "Mozilla/5.0 (compatible; TextBot/1.0)",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
];
const CONVERTIBLE_MIMES: [&str; 19] = [
    "application/pdf",
    "application/x-pdf",
    "application/msword",
    "application/vnd.ms-powerpoint",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/rtf",
    "application/epub+zip",
    "application/x-ipynb+json",
    "application/zip",
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "audio/mpeg",
    "audio/wav",
    "audio/ogg",
];
const CONVERTIBLE_EXTENSIONS: [&str; 17] = [".pdf", ".doc", ".docx", ".ppt", ".pptx", ".xls", ".xlsx", ".rtf", ".epub", ".ipynb", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".mp3", ".wav"];

/// 원본 `ParsedReadUrlTarget`.
pub(super) struct Target {
    pub path: String,
    pub raw: bool,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

/// 원본 `isReadableUrlPath`.
fn is_readable_url_path(v: &str) -> bool {
    let lower = v.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.")
}

/// `^(\d+)(?:([-+])(\d+))?$`.
fn line_range(sel: &str) -> Option<(usize, Option<char>, Option<usize>)> {
    let num = |s: &str| if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) { Some(s.parse::<usize>().unwrap_or(usize::MAX)) } else { None };
    if let Some(n) = num(sel) {
        return Some((n, None, None));
    }
    let pos = sel.find(['-', '+'])?;
    let sep = sel[pos..].chars().next()?;
    Some((num(&sel[..pos])?, Some(sep), Some(num(&sel[pos + 1..])?)))
}

fn embedded_selector(read_path: &str) -> Option<(&str, &str)> {
    let idx = read_path.rfind(':').filter(|i| *i > 0)?;
    let (base, sel) = (&read_path[..idx], &read_path[idx + 1..]);
    if !is_readable_url_path(base) {
        return None;
    }
    if !(sel == "raw" || line_range(sel).is_some()) {
        return None;
    }
    let lower = base.to_ascii_lowercase();
    let full = if lower.starts_with("http://") || lower.starts_with("https://") { base.to_string() } else { format!("https://{base}") };
    Url::parse(&full).ok()?;
    Some((base, sel))
}

/// 원본 `parseReadUrlTarget`.
pub(super) fn parse_target(read_path: &str) -> Result<Option<Target>, ToolError> {
    let embedded = embedded_selector(read_path);
    let url_path = embedded.map_or(read_path, |e| e.0);
    if !is_readable_url_path(url_path) {
        return Ok(None);
    }
    let selector = embedded.map(|e| e.1);
    let raw = selector == Some("raw");
    if let Some((start, sep, rhs)) = selector.filter(|s| *s != "raw").and_then(line_range) {
        if start < 1 {
            return Err(ToolError::new("URL line selector 0 is invalid; lines are 1-indexed. Use :1."));
        }
        let mut end_line = None;
        match sep {
            Some('+') => {
                let r = rhs.unwrap_or(0);
                if r < 1 {
                    return Err(ToolError::new(format!("Invalid range {start}+{r}: count must be >= 1.")));
                }
                end_line = Some(start + r - 1);
            }
            Some(_) => {
                let r = rhs.unwrap_or(0);
                if r < start {
                    return Err(ToolError::new(format!("Invalid range {start}-{r}: end must be >= start.")));
                }
                end_line = Some(r);
            }
            None => {}
        }
        return Ok(Some(Target { path: url_path.to_string(), raw: false, offset: Some(start), limit: end_line.map(|e| e - start + 1) }));
    }
    Ok(Some(Target { path: url_path.to_string(), raw, offset: None, limit: None }))
}

// ─── 가져오기 ────────────────────────────────────────────────────────────

struct Page {
    content: String,
    bytes: Vec<u8>,
    content_type: String,
    content_disposition: Option<String>,
    final_url: String,
    ok: bool,
    status: Option<u16>,
    error: Option<String>,
}

fn normalize_url(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") { url.to_string() } else { format!("https://{url}") }
}

fn is_bot_blocked(status: u16, content: &str) -> bool {
    if status == 403 || status == 503 {
        let l = content.to_lowercase();
        return ["cloudflare", "captcha", "challenge", "blocked", "access denied", "bot detection"].iter().any(|k| l.contains(k));
    }
    false
}

fn has_proxy_env() -> bool {
    ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"].iter().any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()))
}

/// 원본 `loadPage`(+`guardedPublicFetch`): 리다이렉트마다 공개 URL 검사를 다시 하고, 검사한 주소로 고정해 연결한다.
async fn load_page(url: &str, timeout_secs: u64) -> Page {
    let fail = |final_url: &str, error: Option<String>| Page { content: String::new(), bytes: Vec::new(), content_type: String::new(), content_disposition: None, final_url: final_url.to_string(), ok: false, status: None, error };
    let mut current = url.to_string();
    for (attempt, _) in USER_AGENTS.iter().enumerate() {
        current = url.to_string();
        let mut redirects = 0;
        loop {
            if redirects > 10 {
                return fail(&current, Some("Too many redirects (10)".into()));
            }
            if has_proxy_env() {
                return fail(&current, Some("Blocked URL fetch: target URL is not public HTTP(S): proxy or Unix-socket routing is not allowed".into()));
            }
            let (parsed, addresses) = match validate_public_http_url(&current) {
                PublicUrl::Ok { url, addresses } => (url, addresses),
                PublicUrl::Blocked(reason) => return fail(&current, Some(format!("Blocked URL fetch: target URL is not public HTTP(S): {reason}"))),
            };
            let port = parsed.port_or_known_default().unwrap_or(80);
            let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().timeout(Duration::from_secs(timeout_secs)).pool_max_idle_per_host(0);
            if let Some(host) = parsed.host_str().filter(|h| h.parse::<std::net::IpAddr>().is_err() && !h.starts_with('[')) {
                let socks: Vec<std::net::SocketAddr> = addresses.iter().map(|a| std::net::SocketAddr::new(*a, port)).collect();
                builder = builder.resolve_to_addrs(host, &socks);
            }
            let Ok(client) = builder.build() else { return fail(&current, None) };
            let sent = client
                .get(parsed.clone())
                .header("User-Agent", USER_AGENTS[attempt])
                .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
                .header("Accept-Language", "en-US,en;q=0.5")
                .header("Accept-Encoding", "identity")
                .send()
                .await;
            let mut response = match sent {
                Ok(r) => r,
                Err(_) => break,
            };
            let logical = parsed.to_string();
            let status = response.status().as_u16();
            if [301, 302, 303, 307, 308].contains(&status) {
                let Some(location) = response.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string) else {
                    return Page { status: Some(status), ..fail(&logical, Some("Redirect response missing Location header".into())) };
                };
                match parsed.join(&location) {
                    Ok(next) => current = next.to_string(),
                    Err(_) => break,
                }
                redirects += 1;
                continue;
            }
            let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).map(|v| v.split(';').next().unwrap_or("").trim().to_lowercase()).unwrap_or_default();
            let content_disposition = response.headers().get("content-disposition").and_then(|v| v.to_str().ok()).map(str::to_string);
            let mut bytes: Vec<u8> = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(c)) => {
                        bytes.extend_from_slice(&c);
                        if bytes.len() > MAX_BYTES {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            let content = String::from_utf8_lossy(&bytes).into_owned();
            if is_bot_blocked(status, &content) && attempt < USER_AGENTS.len() - 1 {
                break;
            }
            let ok = (200..300).contains(&status);
            return Page { content, bytes, content_type, content_disposition, final_url: logical, ok, status: Some(status), error: None };
        }
    }
    fail(&current, None)
}

// ─── 렌더링 ──────────────────────────────────────────────────────────────

struct Rendered {
    url: String,
    final_url: String,
    content_type: String,
    method: String,
    content: String,
    truncated: bool,
    notes: Vec<String>,
}

/// 원본 `finalizeOutput`.
fn finalize_output(content: &str) -> (String, bool) {
    let re = regex::Regex::new(r"\n{3,}").expect("정적 정규식");
    let cleaned = re.replace_all(content, "\n\n");
    let cleaned = crate::hashline::js_trim(&cleaned).to_string();
    let units: Vec<u16> = cleaned.encode_utf16().collect();
    if units.len() > MAX_OUTPUT_CHARS {
        (String::from_utf16_lossy(&units[..MAX_OUTPUT_CHARS]), true)
    } else {
        (cleaned, false)
    }
}

fn looks_like_html(content: &str) -> bool {
    let t = crate::hashline::js_trim(content).to_lowercase();
    t.starts_with("<!doctype") || t.starts_with("<html") || t.starts_with("<head") || t.starts_with("<body")
}

fn is_generic_mime(mime: &str) -> bool {
    mime.is_empty() || mime == "application/octet-stream" || mime == "binary/octet-stream" || mime == "unknown"
}

/// 원본 `getDispositionFilename`(헤더 길이·제어문자 검사 포함, RFC 8187 UTF-8 값만).
fn disposition_filename(header: &str) -> Option<String> {
    if header.len() > 8192 || header.replace('\t', "").bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let separator = header.find(';')?;
    let param = regex::Regex::new(r#";[ \t]*([!#$%&'*+.^_`|~\w-]+)[ \t]*=[ \t]*(?:"((?:[^"\\]|\\.)*)"|([!#$%&'*+.^_`|~\w-]+))[ \t]*"#).expect("정적 정규식");
    let ext_re = regex::Regex::new(r"(?i)^UTF-8'[A-Za-z0-9-]*'((?:[!#$&+.^_`|~\w-]|%[\da-fA-F]{2})*)$").expect("정적 정규식");
    let (mut plain, mut extended): (Option<String>, Option<String>) = (None, None);
    let unescape = regex::Regex::new(r"\\(.)").expect("정적 정규식");
    let mut seen: Vec<String> = Vec::new();
    let mut offset = separator;
    while offset < header.len() {
        let caps = param.captures_at(header, offset).filter(|c| c.get(0).is_some_and(|m| m.start() == offset))?;
        offset = caps.get(0)?.end();
        let name = caps.get(1)?.as_str().to_lowercase();
        if name != "filename" && name != "filename*" {
            continue;
        }
        if seen.contains(&name) {
            return None;
        }
        seen.push(name.clone());
        let quoted = caps.get(2);
        let value = match quoted {
            Some(q) => unescape.replace_all(q.as_str(), "$1").into_owned(),
            None => caps.get(3).map_or(String::new(), |m| m.as_str().to_string()),
        };
        if name == "filename" {
            if !value.is_empty() {
                plain = Some(value);
            }
            continue;
        }
        let Some(enc) = (if quoted.is_none() { ext_re.captures(&value) } else { None }) else { continue };
        let raw = enc.get(1).map_or("", |m| m.as_str());
        let mut bytes = Vec::new();
        let b = raw.as_bytes();
        let mut i = 0;
        let mut ok = true;
        while i < b.len() {
            if b[i] == b'%' {
                match u8::from_str_radix(raw.get(i + 1..i + 3).unwrap_or("zz"), 16) {
                    Ok(v) => bytes.push(v),
                    Err(_) => ok = false,
                }
                i += 3;
            } else {
                bytes.push(b[i]);
                i += 1;
            }
        }
        if let (true, Ok(s)) = (ok, String::from_utf8(bytes))
            && !s.is_empty()
            && !s.bytes().any(|c| c < 0x20 || c == 0x7f)
        {
            extended = Some(s);
        }
    }
    extended.or(plain)
}

fn path_ext(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// 원본 `getExtensionHint`.
fn extension_hint(url: &str, disposition: Option<&str>) -> String {
    if let Some(d) = disposition
        && let Some(name) = disposition_filename(d)
    {
        return path_ext(&name);
    }
    if let Ok(u) = Url::parse(url) {
        let e = path_ext(u.path());
        if !e.is_empty() {
            return e;
        }
    }
    String::new()
}

fn is_convertible(mime: &str, ext: &str) -> bool {
    CONVERTIBLE_MIMES.contains(&mime) || (CONVERTIBLE_EXTENSIONS.contains(&ext) && (ext != ".pdf" || is_generic_mime(mime)))
}

/// 원본 `formatJson`: 파싱되면 2칸 들여쓰기로 다시 쓴다.
fn format_json(content: &str) -> String {
    fn norm(v: &mut Value) {
        match v {
            Value::Number(n) => {
                if let Some(f) = n.as_f64().filter(|f| n.is_f64() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15) {
                    *v = json!(f as i64);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(norm),
            Value::Object(m) => m.values_mut().for_each(norm),
            _ => {}
        }
    }
    match serde_json::from_str::<Value>(content) {
        Ok(mut v) => {
            norm(&mut v);
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| content.to_string())
        }
        Err(_) => content.to_string(),
    }
}

/// 원본 `isLowQualityOutput`.
fn is_low_quality(content: &str) -> bool {
    let lower = content.to_lowercase();
    if content.encode_utf16().count() < 1024 && ["enable javascript", "javascript required", "turn on javascript", "please enable javascript", "browser not supported"].iter().any(|t| lower.contains(t)) {
        return true;
    }
    let lines: Vec<&str> = content.split('\n').filter(|l| !crate::hashline::js_trim(l).is_empty()).collect();
    let short = lines.iter().filter(|l| crate::hashline::js_trim(l).encode_utf16().count() < 40).count();
    lines.len() > 10 && short as f64 / lines.len() as f64 > 0.7
}

fn failed(url: &str, final_url: &str, content_type: &str, notes: Vec<String>) -> Rendered {
    Rendered { url: url.to_string(), final_url: final_url.to_string(), content_type: content_type.to_string(), method: "failed".into(), content: String::new(), truncated: false, notes }
}

/// 원본 `renderUrl`(전용 처리·대체본 탐색 제외, 위 머리 설명 참고).
async fn render_url(url_in: &str, raw: bool) -> Rendered {
    let mut notes: Vec<String> = Vec::new();
    let url = normalize_url(url_in);
    let public = match validate_public_http_url(&url) {
        PublicUrl::Ok { url, .. } => url.to_string(),
        PublicUrl::Blocked(reason) => {
            notes.push(format!("Blocked URL fetch: target URL is not public HTTP(S): {reason}"));
            return failed(&url, &url, "unknown", notes);
        }
    };
    let url = public;
    let page = load_page(&url, 30).await;
    if !page.ok {
        let note = page.error.clone().unwrap_or_else(|| page.status.map_or("Failed to fetch URL".into(), |s| format!("Failed to fetch URL (HTTP {s})")));
        notes.push(note);
        let final_url = if page.final_url.is_empty() { url.clone() } else { page.final_url.clone() };
        let ct = if page.content_type.is_empty() { "unknown".to_string() } else { page.content_type.clone() };
        return failed(&url, &final_url, &ct, notes);
    }
    let final_url = page.final_url.clone();
    let raw_content = page.content.clone();
    let mime = page.content_type.clone();
    let ext_hint = extension_hint(&final_url, None);
    let done = |content_type: &str, method: &str, content: &str, notes: Vec<String>| {
        let (c, truncated) = finalize_output(content);
        Rendered { url: url.clone(), final_url: final_url.clone(), content_type: content_type.to_string(), method: method.to_string(), content: c, truncated, notes }
    };
    let is_pdf0 = mime == "application/pdf" || mime == "application/x-pdf" || (ext_hint == ".pdf" && is_generic_mime(&mime));
    if raw && is_pdf0 {
        return done(&mime, "raw", &raw_content, notes);
    }
    let effective_ext = if !raw && is_generic_mime(&mime) { extension_hint(&final_url, page.content_disposition.as_deref()) } else { ext_hint.clone() };
    let is_pdf = mime == "application/pdf" || mime == "application/x-pdf" || (effective_ext == ".pdf" && is_generic_mime(&mime));
    if mime.starts_with("image/") || (is_generic_mime(&mime) && [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg"].contains(&effective_ext.as_str())) {
        notes.push("Image rendering is not supported by this client; returning text metadata only".into());
    } else if is_pdf || is_convertible(&mime, &effective_ext) {
        let ext = if is_pdf { ".pdf".to_string() } else { extension_hint(&final_url, page.content_disposition.as_deref()) };
        let ext = if ext.is_empty() { ext_hint.clone() } else { ext };
        match super::read_doc::convert_bytes(&page.bytes, &ext) {
            Ok(text) if !crate::hashline::js_trim(&text).is_empty() => {
                notes.push(if is_pdf { "Extracted PDF with native inspector".into() } else { "Converted with markit".into() });
                return done(&mime, if is_pdf { "pdf" } else { "markit" }, &text, notes);
            }
            Ok(_) => notes.push(if is_pdf { "PDF conversion produced no usable output".into() } else { "markit conversion produced no usable output".into() }),
            Err(e) => notes.push(format!("{} failed: {e}", if is_pdf { "PDF conversion" } else { "markit conversion" })),
        }
        if is_pdf {
            return failed(&url, &final_url, &mime, notes);
        }
    }
    let is_html = mime.contains("html") || mime.contains("xhtml");
    let is_json = mime.contains("json");
    let is_text = mime.contains("text/plain") || mime.contains("text/markdown");
    if is_json {
        return done(&mime, "json", &format_json(&raw_content), notes);
    }
    if is_text && !looks_like_html(&raw_content) {
        return done(&mime, "text", &raw_content, notes);
    }
    if is_html && !raw {
        let markdown = super::read_html_md::html_to_markdown_clean(&raw_content);
        let usable = markdown.as_ref().filter(|m| crate::hashline::js_trim(m).encode_utf16().count() > 100 && !is_low_quality(m));
        if let Some(m) = usable {
            return done(&mime, "native", m, notes);
        }
        if let Some(m) = markdown.as_ref().filter(|m| crate::hashline::js_trim(m).encode_utf16().count() > 100) {
            // 품질이 낮은 변환: 원본은 문서 링크·llms.txt 대체를 더 시도하지만 여기서는 그대로 돌려준다.
            notes.push("Page appears to require JavaScript or is mostly navigation".into());
            return done(&mime, "native", m, notes);
        }
        notes.push("native HTML rendering failed".into());
        return done(&mime, "raw-html", &raw_content, notes);
    }
    done(&mime, "raw", &raw_content, notes)
}

// ─── 캐시와 읽기 ─────────────────────────────────────────────────────────

#[derive(Clone)]
struct CacheEntry {
    artifact_id: Option<String>,
    details: Map<String, Value>,
    output: String,
    preamble_chars: usize,
    truncated: bool,
}

struct Cache {
    map: HashMap<String, CacheEntry>,
    order: VecDeque<String>,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache { map: HashMap::new(), order: VecDeque::new() }))
}

fn cache_key(cwd: &Path, requested: &str, raw: bool) -> String {
    format!("cwd:{}::{}::{}", cwd.display(), if raw { "raw" } else { "rendered" }, normalize_url(requested))
}

fn cache_put(cwd: &Path, requested: &str, raw: bool, entry: &CacheEntry) {
    let final_url = entry.details.get("finalUrl").and_then(Value::as_str).unwrap_or(requested).to_string();
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    for key in [cache_key(cwd, requested, raw), cache_key(cwd, &final_url, raw)] {
        if c.map.insert(key.clone(), entry.clone()).is_none() {
            c.order.push_back(key);
        }
    }
    while c.map.len() > READ_URL_CACHE_MAX_KEYS {
        let Some(oldest) = c.order.pop_front() else { break };
        c.map.remove(&oldest);
    }
}

/// UTF-16 단위 길이(원본 `String.length`).
fn u16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// UTF-16 단위로 `[start, end)`를 자른다.
fn u16_slice(s: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let end = end.min(units.len());
    let start = start.min(end);
    String::from_utf16_lossy(&units[start..end])
}

fn build_preamble(final_url: &str, content_type: &str, method: &str, notes: &[String]) -> String {
    let mut p = format!("URL: {final_url}\nContent-Type: {content_type}\nMethod: {method}\n");
    if !notes.is_empty() {
        p.push_str(&format!("Notes: {}\n", notes.join("; ")));
    }
    p.push_str("\n---\n\n");
    p
}

fn build_entry(target: &Target, artifacts_dir: Option<&Path>, ensure_artifact: bool) -> CacheEntry {
    let rendered = tokio::runtime::Handle::current().block_on(render_url(&target.path, target.raw));
    let preamble = build_preamble(&rendered.final_url, &rendered.content_type, &rendered.method, &rendered.notes);
    let output = format!("{preamble}{}", rendered.content);
    let mut details = Map::new();
    details.insert("kind".into(), json!("url"));
    details.insert("url".into(), json!(rendered.url));
    details.insert("finalUrl".into(), json!(rendered.final_url));
    details.insert("contentType".into(), json!(rendered.content_type));
    details.insert("method".into(), json!(rendered.method));
    details.insert("truncated".into(), json!(rendered.truncated));
    details.insert("notes".into(), json!(rendered.notes));
    let artifact_id = if ensure_artifact { persist_artifact(artifacts_dir, &output) } else { None };
    CacheEntry { artifact_id, details, output, preamble_chars: u16_len(&preamble), truncated: rendered.truncated }
}

/// 원본 `persistReadUrlArtifact`: 겹싼 전체 출력을 산출물로 남긴다.
fn persist_artifact(dir: Option<&Path>, output: &str) -> Option<String> {
    crate::artifact::save(dir?, &wrap_untrusted_content(output), "read").ok()
}

fn load_entry(cwd: &Path, target: &Target, artifacts_dir: Option<&Path>, ensure_artifact: bool, prefer_cached: bool) -> CacheEntry {
    if prefer_cached {
        let hit = cache().lock().unwrap_or_else(|e| e.into_inner()).map.get(&cache_key(cwd, &target.path, target.raw)).cloned();
        if let Some(mut entry) = hit {
            if ensure_artifact && entry.artifact_id.is_none() {
                entry.artifact_id = persist_artifact(artifacts_dir, &entry.output);
            }
            cache_put(cwd, &target.path, target.raw, &entry);
            return entry;
        }
    }
    let fresh = build_entry(target, artifacts_dir, ensure_artifact);
    cache_put(cwd, &target.path, target.raw, &fresh);
    fresh
}

/// 원본 `execute`의 URL 가지(`read.ts:2696-2747`).
pub(super) fn read_url(cwd: &Path, target: &Target, artifacts_dir: Option<&Path>, explicit: Option<Direction>, fetch_enabled: bool, display: DisplayMode) -> Result<ToolResult, ToolError> {
    if !fetch_enabled {
        return Err(ToolError::new("URL reads are disabled by settings."));
    }
    // 원본 `resolveEffectiveDirection(.., "url-cache-page"|"url-reader")`: 명시하지 않으면 머리.
    let direction = explicit.unwrap_or(Direction::Head);
    if target.offset.is_some() || target.limit.is_some() {
        let cached = load_entry(cwd, target, artifacts_dir, true, true);
        let mut details = cached.details.clone();
        let final_url = details.get("finalUrl").and_then(Value::as_str).unwrap_or("").to_string();
        let mut opts = MemOpts::new("URL output");
        opts.details = std::mem::take(&mut details);
        opts.source = Source::Url(final_url);
        opts.immutable = true;
        opts.wrap_untrusted = true;
        opts.direction = direction;
        opts.protected_prefix_chars = Some(cached.preamble_chars);
        opts.metadata_body_relative = true;
        return Ok(build_text(&cached.output, target.offset, target.limit, opts, display));
    }
    Ok(execute_read_url(cwd, target, artifacts_dir, direction))
}

/// 원본 `executeReadUrl`(캐시 항목은 겹싸지 않은 상태이므로 겹싼 출력 분기는 쓰지 않는다).
fn execute_read_url(cwd: &Path, target: &Target, artifacts_dir: Option<&Path>, direction: Direction) -> ToolResult {
    let mut entry = load_entry(cwd, target, artifacts_dir, false, true);
    let preamble_chars = entry.preamble_chars;
    let total_units = u16_len(&entry.output);
    let truncation_input = if direction == Direction::Head { entry.output.clone() } else { u16_slice(&entry.output, preamble_chars, total_units) };
    let truncation: TruncationResult = match direction {
        Direction::Head => truncate_head(&truncation_input, FETCH_DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES),
        Direction::Last => truncate_tail(&truncation_input, FETCH_DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES),
        Direction::Both => truncate_middle(&truncation_input, MiddleBudget::new(FETCH_DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES)),
    };
    let needs_artifact = truncation.is_truncated();
    if needs_artifact && entry.artifact_id.is_none() {
        entry.artifact_id = persist_artifact(artifacts_dir, &entry.output);
        cache_put(cwd, &target.path, target.raw, &entry);
    }
    let output = if direction != Direction::Head {
        if needs_artifact { format!("{}{}", u16_slice(&entry.output, 0, preamble_chars), truncation.content) } else { entry.output.clone() }
    } else {
        truncation.content.clone()
    };
    let mut details = entry.details.clone();
    let was_truncated = entry.truncated || needs_artifact;
    details.insert("truncated".into(), json!(was_truncated));
    let final_url = details.get("finalUrl").and_then(Value::as_str).unwrap_or("").to_string();
    // 캐시 항목은 겹싸지 않았으므로 방향과 상관없이 겹싸서 돌려준다.
    let text = wrap_untrusted_content(&output);
    let mut b = ResultBuilder::new(details).content(vec![UserContentBlock::text(text)]).source_url(final_url);
    let meta_direction = match direction {
        Direction::Both => MetaDirection::Middle,
        Direction::Last => MetaDirection::Tail,
        Direction::Head => MetaDirection::Head,
    };
    if needs_artifact {
        b = b.truncation(&truncation, meta_direction, &TruncationOptions { artifact_id: entry.artifact_id.clone(), max_bytes: (direction != Direction::Head).then_some(DEFAULT_MAX_BYTES), ..Default::default() });
    } else if entry.truncated {
        // 원본 `truncationFromText`: 본문이 `MAX_OUTPUT_CHARS`에서 잘렸다.
        let reported = if direction == Direction::Head { entry.output.as_str() } else { truncation_input.as_str() };
        let output_lines = reported.split('\n').count();
        let output_bytes = reported.len();
        let total_bytes = (output_bytes + 1).max(MAX_OUTPUT_CHARS + 1);
        let result = TruncationResult {
            content: String::new(),
            truncated: Some(true),
            truncated_by: Some(By::Bytes),
            total_lines: output_lines + 1,
            total_bytes,
            output_lines: Some(output_lines),
            output_bytes: Some(output_bytes),
            ..Default::default()
        };
        b = b.truncation(&result, meta_direction, &TruncationOptions { max_bytes: Some(MAX_OUTPUT_CHARS), ..Default::default() });
    }
    b.done()
}

/// `read`가 URL 가지로 보낼지 정한다(선택자 오류도 여기서 낸다).
pub(super) fn try_read(cwd: &Path, raw_path: &str, artifacts_dir: Option<&Path>, explicit: Option<Direction>, fetch_enabled: bool, display: DisplayMode) -> Option<Result<ToolResult, ToolError>> {
    match parse_target(raw_path) {
        Ok(None) => None,
        Ok(Some(target)) => Some(read_url(cwd, &target, artifacts_dir, explicit, fetch_enabled, display)),
        Err(e) => Some(Err(e)),
    }
}

//! 번들 확장 `grok-cli-vendor`(공급자 `grok-build`, api `grok-cli-responses`)의 순수 부분.
//!
//! 원본: `coding-agent/src/defaults/gjc/extensions/grok-cli-vendor/src/` 의
//! `models/catalog.ts`(모델 표·추론 강도 상한), `shared/base-url.ts`(기본 주소와 안전하지 않은 재정의 무시),
//! `provider/version-manager.ts`(426 응답에서 배우는 최소 버전), `provider/stream.ts`(헤더), `payload/sanitize.ts`(요청 본문 정리).
//! 등록(OAuth 이름·추가 인자·`modifyModels`)과 환경변수 우회는 `gjc-session`·`gjc-cli`가 이 모듈을 불러 쓴다.
//!
//! 원본과 다른 점: 원본은 `before_provider_request` 핸들러가 던진 오류를 삼키고(`runner.ts` `#runHandlerWithTimeout`) 확장 오류로만 알린다.
//! 여기서는 같은 시점(본문을 만든 직후)에 [`sanitize_payload`]를 부르고 오류는 같게 삼킨다(그때까지 바뀐 본문은 그대로 남는다).
//! 확장 오류 알림 창구가 이 재구현에 없어 알리지는 않는다.

use gjc_core::{Api, Effort, Model, ModelCost, StreamOptions};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const PROVIDER: &str = "grok-build";
pub const OAUTH_NAME: &str = "Grok Build";
pub const DEFAULT_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
const ALLOWED_HOSTS: [&str; 1] = ["cli-chat-proxy.grok.com"];
const UNSAFE_BASE_URL_ENV: &str = "GJC_GROK_CLI_ALLOW_UNSAFE_BASE_URL";
/// 원본 `GROK_BUILD_XAI_AUTHORIZE_PARAMS`(`register.ts:23`): xAI 로그인 주소에 더하는 인자.
pub const AUTHORIZE_PARAMS: [(&str, &str); 2] = [("plan", "generic"), ("referrer", "gjc-grok-cli")];
/// 원본 `GROK_CLI_OAUTH_TOKEN` 환경변수 우회.
pub const OAUTH_TOKEN_ENV: &str = "GROK_CLI_OAUTH_TOKEN";

// ───────────────────────── 기본 주소 ─────────────────────────

fn normalize_base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

fn is_allowed_credential_host(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| ALLOWED_HOSTS.contains(&h.to_lowercase().as_str())))
}

/// 운영자 환경만 본다(`$pickCredentialEnv('GJC_GROK_CLI_BASE_URL','GROK_CLI_BASE_URL')`). `env`는 프로젝트 `.env`를 읽지 않는 자격 환경 조회기다.
fn configured_base_url(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    ["GJC_GROK_CLI_BASE_URL", "GROK_CLI_BASE_URL"].iter().find_map(|n| env(n).filter(|v| !v.is_empty()))
}

fn unsafe_override_allowed(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env(UNSAFE_BASE_URL_ENV).as_deref() == Some("1")
}

/// 원본 `getBaseUrl`: 허용 호스트(https `cli-chat-proxy.grok.com`)이거나 안전하지 않은 재정의를 켠 때만 재정의를 따른다.
pub fn base_url(env: &dyn Fn(&str) -> Option<String>) -> String {
    let Some(configured) = configured_base_url(env) else { return DEFAULT_BASE_URL.to_string() };
    let normalized = normalize_base_url(&configured);
    if is_allowed_credential_host(&normalized) || unsafe_override_allowed(env) {
        return normalized;
    }
    DEFAULT_BASE_URL.to_string()
}

/// 원본 `isGrokBuildBaseUrlOverrideIgnored`: 재정의가 있는데 무시됐는가(`session_start` 경고 조건).
pub fn base_url_override_ignored(env: &dyn Fn(&str) -> Option<String>) -> bool {
    let Some(configured) = configured_base_url(env) else { return false };
    !is_allowed_credential_host(&normalize_base_url(&configured)) && !unsafe_override_allowed(env)
}

// ───────────────────────── 버전 관리 ─────────────────────────

const FALLBACK_VERSION: &str = "1.0.13";
/// xAI가 가장 최근 426에서 요구한 최소 버전. 서버가 말한 최소는 거짓이 되지 않으므로 만료가 없다.
static LEARNED_VERSION: Mutex<Option<String>> = Mutex::new(None);

fn learned() -> std::sync::MutexGuard<'static, Option<String>> {
    LEARNED_VERSION.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 원본 `getGrokCliVersion`: 426에서 배운 값(내려가지 않는다), 없으면 `1.0.13`.
pub fn client_version() -> String {
    learned().clone().unwrap_or_else(|| FALLBACK_VERSION.to_string())
}

/// 원본 `parseMinimumVersionFrom426`: "…update to version A.B.C or later".
pub fn parse_minimum_version_from_426(body: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(?i)update to version (\d+\.\d+\.\d+) or later\b").expect("정규식"));
    re.captures(body).map(|c| c[1].to_string())
}

fn is_version_greater(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> { v.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect() };
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (pa.get(i).copied().unwrap_or(0), pb.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// 원본 `updateVersionFromError`: 426 본문의 최소 버전이 지금 값보다 크면 배운다(내려가지 않는다). 다음 요청에 쓸 버전을 돌려준다.
pub fn update_version_from_error(body: &str) -> String {
    if let Some(min) = parse_minimum_version_from_426(body) {
        let mut guard = learned();
        let current = guard.clone().unwrap_or_else(|| FALLBACK_VERSION.to_string());
        if is_version_greater(&min, &current) {
            *guard = Some(min);
        }
    }
    client_version()
}

/// 시험용: 배운 버전을 비운다(원본 `resetVersionCache`).
pub fn reset_version_cache() {
    *learned() = None;
}

// ───────────────────────── 모델 표 ─────────────────────────

/// 원본 `GrokCliModelConfig`.
#[derive(Debug, Clone, PartialEq)]
pub struct GrokModel {
    pub id: String,
    pub name: String,
    pub reasoning: bool,
    pub input: Vec<&'static str>,
    pub cost: ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    /// 원본 `thinkingLevelMap`: 추론 강도를 받지 않는 모델의 표(`None` 값은 JSON null).
    pub thinking_level_map: Option<Vec<(&'static str, Option<&'static str>)>>,
}

const fn cost(input: f64, output: f64, cache_read: f64, cache_write: f64) -> ModelCost {
    ModelCost { input, output, cache_read, cache_write }
}
const COST_BUILD: ModelCost = cost(1.0, 2.0, 0.2, 0.2);
const COST_COMPOSER_FAST: ModelCost = cost(3.0, 15.0, 0.5, 0.0);
const COST_43: ModelCost = cost(1.25, 2.5, 0.2, 0.0);
const COST_45: ModelCost = cost(2.0, 6.0, 0.5, 0.0);
const COST_46: ModelCost = cost(2.0, 6.0, 0.5, 0.0);
const COST_420: ModelCost = cost(2.0, 6.0, 0.2, 0.0);

const NO_REASONING_MAP: [(&str, Option<&str>); 6] = [("off", Some("none")), ("minimal", None), ("low", None), ("medium", None), ("high", None), ("xhigh", None)];

fn model(id: &str, name: &str, reasoning: bool, cost: ModelCost, context_window: u64, map: bool) -> GrokModel {
    GrokModel {
        id: id.into(),
        name: name.into(),
        reasoning,
        input: vec!["text", "image"],
        cost,
        context_window,
        max_tokens: 30_000,
        thinking_level_map: map.then(|| NO_REASONING_MAP.to_vec()),
    }
}

/// 원본 `FALLBACK_MODELS`(`catalog.ts:48`).
fn fallback_models() -> Vec<GrokModel> {
    vec![
        model("grok-composer-2.5-fast", "Composer 2.5 Fast (Grok CLI)", false, COST_COMPOSER_FAST, 200_000, true),
        model("grok-build", "Grok Build", true, COST_BUILD, 512_000, false),
        model("grok-4.3", "Grok 4.3", true, COST_43, 1_000_000, false),
        model("grok-4.6", "Grok 4.6", true, COST_46, 500_000, false),
        model("grok-4.5", "Grok 4.5", true, COST_45, 500_000, false),
        model("grok-4.20-0309-reasoning", "Grok 4.20 Reasoning", true, COST_420, 2_000_000, false),
        model("grok-4.20-0309-non-reasoning", "Grok 4.20 Non-Reasoning", false, COST_420, 2_000_000, true),
        model("grok-4.20-multi-agent-0309", "Grok 4.20 Multi-Agent", true, COST_420, 2_000_000, false),
    ]
}

/// 원본 `MODEL_ALIASES`.
fn alias(name: &str) -> Option<&'static str> {
    match name {
        "grok-4.6-latest" => Some("grok-4.6"),
        "grok-4.5-latest" => Some("grok-4.5"),
        "grok-build-latest" => Some("grok-4.5"),
        _ => None,
    }
}

fn canonical_model_name(model_id: &str) -> String {
    let name = model_id.rsplit('/').next().unwrap_or(model_id).to_lowercase();
    alias(&name).map(str::to_string).unwrap_or(name)
}

fn matches_model_family(name: &str, family: &str) -> bool {
    if name == family {
        return true;
    }
    let Some(suffix) = name.strip_prefix(family).and_then(|r| r.strip_prefix('-')) else { return false };
    suffix.split('-').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

/// 원본 `REASONING_EFFORT_CAPS`.
const REASONING_EFFORT_CAPS: [(&str, Effort); 5] = [
    ("grok-3-mini", Effort::High),
    ("grok-4.3", Effort::High),
    ("grok-4.5", Effort::High),
    ("grok-4.6", Effort::Xhigh),
    ("grok-4.20-multi-agent", Effort::Xhigh),
];

/// 원본 `getMaxReasoningEffort`.
pub fn max_reasoning_effort(model_id: &str) -> Option<Effort> {
    let name = canonical_model_name(model_id);
    REASONING_EFFORT_CAPS.iter().find(|(prefix, _)| matches_model_family(&name, prefix)).map(|(_, max)| *max)
}

/// 원본 `supportsReasoningEffort`.
pub fn supports_reasoning_effort(model_id: &str) -> bool {
    let name = canonical_model_name(model_id);
    if !REASONING_EFFORT_CAPS.iter().any(|(prefix, _)| matches_model_family(&name, prefix)) {
        return false;
    }
    if let Some(m) = resolve_models().into_iter().find(|m| canonical_model_name(&m.id) == name) {
        if !m.reasoning {
            return false;
        }
        return match &m.thinking_level_map {
            None => true,
            Some(map) => map.iter().any(|(_, level)| level.is_some_and(|l| l != "none")),
        };
    }
    // `GJC_GROK_CLI_MODELS` 목록에 없는 추론 강도 모델도 접두를 따른다(불필요한 400을 피한다).
    true
}

/// 원본 `resolveModels`: `GJC_GROK_CLI_MODELS`(쉼표 목록)가 있으면 표를 걸러 순서를 바꾸고, 모르는 id는 기본값을 준다.
pub fn resolve_models() -> Vec<GrokModel> {
    let env: Vec<String> = std::env::var("GJC_GROK_CLI_MODELS").unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    resolve_models_from(&env)
}

fn resolve_models_from(env: &[String]) -> Vec<GrokModel> {
    let fallback = fallback_models();
    if env.is_empty() {
        return fallback;
    }
    env.iter()
        .map(|id| {
            let canonical = canonical_model_name(id);
            if let Some(found) = fallback.iter().find(|m| m.id.to_lowercase() == canonical) {
                return if found.id == *id { found.clone() } else { GrokModel { id: id.clone(), ..found.clone() } };
            }
            GrokModel {
                id: id.clone(),
                name: id.clone(),
                reasoning: true,
                input: vec!["text"],
                cost: COST_BUILD,
                context_window: 1_000_000,
                max_tokens: 30_000,
                thinking_level_map: None,
            }
        })
        .collect()
}

// ───────────────────────── 요청 준비 ─────────────────────────

/// `stream` 한 번의 준비 결과: 전송에 쓸 모델·옵션과 첫 요청의 `x-grok-client-version`.
pub struct Prepared {
    pub model: Model,
    pub options: StreamOptions,
    pub version: String,
}

/// 원본 `streamGrokCli`(`stream.ts:30`): cli-chat-proxy 헤더를 더하고 모델 api를 `openai-responses`로 바꾼다.
/// 원본도 `responsesModel = {...model, api: 'openai-responses'}`로 부르므로 만들어지는 메시지의 `api`도 `openai-responses`다.
pub fn prepare(model: &Model, options: &StreamOptions) -> Prepared {
    let version = client_version();
    let mut options = options.clone();
    options.headers.insert("x-grok-client-identifier".into(), "gjc-grok-cli".into());
    options.headers.insert("x-grok-client-version".into(), version.clone());
    options.headers.insert("x-xai-token-auth".into(), "xai-grok-cli".into());
    options.headers.insert("x-grok-model-override".into(), model.id.clone());
    if let Some(id) = options.session_id.clone().filter(|s| !s.is_empty()) {
        options.headers.insert("x-grok-conv-id".into(), id);
    }
    let mut model = model.clone();
    model.api = Api::OpenAiResponses;
    Prepared { model, options, version }
}

/// 426 응답이 재시도 대상인가(`wrapFetchForVersionHandling`): 본문에 최소 버전이 있고, 그것을 배운 값이 처음 보낸 버전과 다르면 새 버전을 돌려준다.
pub fn retry_version_for_426(body: &str, requested: &str) -> Option<String> {
    parse_minimum_version_from_426(body)?;
    let learned = update_version_from_error(body);
    (learned != requested).then_some(learned)
}

// ───────────────────────── 요청 본문 정리 ─────────────────────────

/// JS `String.prototype.trim`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn is_text_type(t: &str) -> bool {
    matches!(t, "text" | "input_text" | "output_text")
}

fn text_from_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part {
                Value::String(s) => s.clone(),
                Value::Object(o) => match (o.get("type").and_then(Value::as_str), o.get("text").and_then(Value::as_str)) {
                    (Some(t), Some(text)) if is_text_type(t) => text.to_string(),
                    _ => String::new(),
                },
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn strip_shell_quotes(value: &str) -> String {
    let t = js_trim(value);
    let b = t.as_bytes();
    if b.len() >= 2 && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\'')) {
        return t[1..t.len() - 1].to_string();
    }
    t.to_string()
}

/// `stripShellQuotes(v).replace(/\\([\\\s'"()&;@])/g, '$1')`.
fn unescape_shell_path(value: &str) -> String {
    let s = strip_shell_quotes(value);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&n) = chars.peek()
            && (n == '\\' || n.is_whitespace() || matches!(n, '\'' | '"' | '(' | ')' | '&' | ';' | '@'))
        {
            out.push(n);
            chars.next();
            continue;
        }
        out.push(c);
    }
    out
}

fn image_mime_type_for_path(path: &Path) -> Result<&'static str, String> {
    match path.extension().and_then(|e| e.to_str()).map(str::to_lowercase).as_deref() {
        Some("jpg") | Some("jpeg") => Ok("image/jpeg"),
        Some("png") => Ok("image/png"),
        _ => Err("xAI image understanding supports local .jpg, .jpeg, and .png files only".into()),
    }
}

fn ensure_path_within_workspace(cwd: &Path, file_path: &Path) -> Result<PathBuf, String> {
    let real_cwd = std::fs::canonicalize(cwd).map_err(|e| e.to_string())?;
    let real_path = std::fs::canonicalize(file_path).map_err(|e| e.to_string())?;
    if real_path != real_cwd && !real_path.starts_with(&real_cwd) {
        return Err("Image path is outside the workspace".into());
    }
    Ok(real_path)
}

/// Node `fileURLToPath`(POSIX): 호스트가 비었거나 localhost, 경로에 `%2F`가 없어야 한다.
fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let path = if rest.starts_with('/') { rest } else { rest.strip_prefix("localhost")?.starts_with('/').then(|| &rest["localhost".len()..])? };
    if path.to_lowercase().contains("%2f") {
        return None;
    }
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

/// `path.resolve(cwd, p)`: 절대 경로면 그대로, 아니면 cwd에 붙이고 `.`·`..`을 낱말 수준에서 정리한다.
fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    let joined = if Path::new(p).is_absolute() { PathBuf::from(p) } else { cwd.join(p) };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_local_image_path(value: &str, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let cleaned = unescape_shell_path(value);
    if cleaned.is_empty() {
        return Ok(None);
    }
    if cleaned.starts_with("file://") {
        return match file_url_to_path(&cleaned) {
            Some(p) if p.exists() => ensure_path_within_workspace(cwd, &p).map(Some),
            _ => Ok(None),
        };
    }
    let candidate = resolve_path(cwd, &cleaned);
    if candidate.exists() { ensure_path_within_workspace(cwd, &candidate).map(Some) } else { Ok(None) }
}

fn normalize_image_input(value: &Value, cwd: &Path) -> Result<Option<String>, String> {
    let Some(s) = value.as_str().filter(|s| !js_trim(s).is_empty()) else { return Ok(None) };
    let cleaned = strip_shell_quotes(s);
    let lower = cleaned.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("data:image/") {
        return Ok(Some(cleaned));
    }
    let Some(local) = resolve_local_image_path(&cleaned, cwd)? else {
        return Err(format!("Image file does not exist or is not a valid URL: {cleaned}"));
    };
    let mime = image_mime_type_for_path(&local)?;
    let data = std::fs::read(&local).map_err(|e| e.to_string())?;
    Ok(Some(format!("data:{mime};base64,{}", base64_encode(&data))))
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn image_url_and_detail(obj: &Map<String, Value>) -> (Option<Value>, Option<Value>) {
    match obj.get("image_url") {
        Some(Value::Object(o)) => (o.get("url").cloned(), o.get("detail").cloned()),
        Some(Value::Array(_)) => (None, None),
        other => (other.cloned(), obj.get("detail").cloned()),
    }
}

fn nonempty_str(v: &Option<Value>) -> Option<&str> {
    v.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn normalize_image_parts(value: &Value, cwd: &Path) -> Result<Value, String> {
    match value {
        Value::Array(items) => items.iter().map(|i| normalize_image_parts(i, cwd)).collect::<Result<Vec<_>, _>>().map(Value::Array),
        Value::Object(src) => {
            let mut obj = src.clone();
            if obj.get("type").and_then(Value::as_str) == Some("image")
                && let (Some(data), Some(mime)) = (obj.get("data").and_then(Value::as_str), obj.get("mimeType").and_then(Value::as_str))
            {
                let detail = obj.get("detail").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto");
                return Ok(json!({"type": "input_image", "image_url": format!("data:{mime};base64,{data}"), "detail": detail}));
            }
            if obj.get("type").and_then(Value::as_str) == Some("image_url") {
                let (image_url, detail) = image_url_and_detail(&obj);
                obj.insert("type".into(), json!("input_image"));
                match image_url {
                    Some(v) => {
                        obj.insert("image_url".into(), v);
                    }
                    None => {
                        obj.shift_remove("image_url");
                    }
                }
                if let Some(d) = nonempty_str(&detail) {
                    obj.insert("detail".into(), json!(d));
                }
            }
            if obj.get("type").and_then(Value::as_str) == Some("input_image") {
                let (image_url, detail) = image_url_and_detail(&obj);
                if let Some(url) = &image_url
                    && let Some(normalized) = normalize_image_input(url, cwd)?
                {
                    obj.insert("image_url".into(), json!(normalized));
                }
                if let Some(d) = nonempty_str(&detail) {
                    obj.insert("detail".into(), json!(d));
                }
                if obj.get("detail").and_then(Value::as_str).is_none_or(str::is_empty) {
                    obj.insert("detail".into(), json!("auto"));
                }
            }
            for key in ["content", "output"] {
                if let Some(arr @ Value::Array(_)) = obj.get(key) {
                    let normalized = normalize_image_parts(arr, cwd)?;
                    obj.insert(key.into(), normalized);
                }
            }
            Ok(Value::Object(obj))
        }
        other => Ok(other.clone()),
    }
}

fn is_input_image_part(v: &Value) -> bool {
    v.get("type").and_then(Value::as_str) == Some("input_image")
}

fn rewrite_function_call_output(input: Vec<Value>) -> Vec<Value> {
    let mut rewritten = Vec::with_capacity(input.len());
    for item in input {
        let is_target = item.get("type").and_then(Value::as_str) == Some("function_call_output") && item.get("output").is_some_and(Value::is_array);
        if !is_target {
            rewritten.push(item);
            continue;
        }
        let parts = item["output"].as_array().cloned().unwrap_or_default();
        let image_parts: Vec<Value> = parts.iter().filter(|p| is_input_image_part(p)).cloned().collect();
        let mut chunks: Vec<String> = Vec::new();
        for part in parts.iter().filter(|p| !is_input_image_part(p)) {
            match part {
                Value::String(s) => chunks.push(s.clone()),
                Value::Object(o) => {
                    if let Some(t) = o.get("text").and_then(Value::as_str) {
                        chunks.push(t.to_string());
                    }
                }
                _ => {}
            }
        }
        let joined = chunks.join("\n");
        let output_text = if joined.is_empty() { "(tool returned no text output)".to_string() } else { joined };
        let call_id = item.get("call_id").cloned();
        let mut next = item;
        next["output"] = json!(output_text);
        rewritten.push(next);
        let count = image_parts.len();
        if count > 0 {
            let call = match call_id.as_ref().filter(|v| truthy(v)) {
                Some(Value::String(s)) => format!(" ({s})"),
                Some(Value::Number(n)) => format!(" ({n})"),
                Some(Value::Bool(b)) => format!(" ({b})"),
                Some(_) => " ([object Object])".to_string(),
                None => String::new(),
            };
            let plural = if count == 1 { "" } else { "s" };
            let label = format!("The previous tool result{call} included {count} image{plural}. Use the attached image{plural} as the visual output from that tool.");
            let mut content = vec![json!({"type": "input_text", "text": label})];
            content.extend(image_parts);
            rewritten.push(json!({"role": "user", "content": content}));
        }
    }
    rewritten
}

fn is_replayed_or_unsupported_input_item(obj: &Map<String, Value>) -> bool {
    let t = obj.get("type").and_then(Value::as_str).unwrap_or("");
    matches!(t, "reasoning" | "reasoning.encrypted_content" | "encrypted_content" | "item_reference")
        || t.starts_with("reasoning")
        || obj.contains_key("encrypted_content")
        || obj.contains_key("reasoning_encrypted_content")
}

fn is_empty_message_item(obj: &Map<String, Value>) -> bool {
    match obj.get("content") {
        Some(Value::String(s)) => js_trim(s).is_empty(),
        Some(Value::Array(parts)) => {
            parts.is_empty()
                || parts.iter().all(|part| match part {
                    Value::String(s) => s.is_empty(),
                    Value::Object(p) => {
                        let t = p.get("type").and_then(Value::as_str).unwrap_or("");
                        is_text_type(t) && p.get("text").and_then(Value::as_str).is_none_or(|s| js_trim(s).is_empty())
                    }
                    _ => true,
                })
        }
        _ => false,
    }
}

fn normalize_reasoning_effort(model_id: &str, value: Option<&Value>) -> Option<Value> {
    let effort = match value {
        Some(Value::String(s)) if s == "minimal" => Some(json!("low")),
        other => other.cloned(),
    };
    let Some(Value::String(s)) = &effort else { return effort };
    let Some(max) = max_reasoning_effort(model_id) else { return effort };
    // `THINKING_EFFORTS.indexOf`: 모르는 값은 -1이라 어떤 상한보다도 작다.
    match Effort::parse(s) {
        Some(e) if e > max => Some(json!(max.as_str())),
        _ => effort,
    }
}

/// 원본 `sanitizePayload`(`sanitize.ts:262`): xAI Responses(cli-chat-proxy)가 받지 않는 요청 모양을 고친다. 본문을 제자리에서 바꾼다.
/// 오류(이미지 파일 문제)가 나면 그때까지 바뀐 본문을 남기고 오류를 돌려준다(원본도 던지기 전의 변경이 남는다).
pub fn sanitize_payload(next: &mut Map<String, Value>, model_id: &str, session_id: Option<&str>, cwd: &Path) -> Result<(), String> {
    if let Some(Value::Array(src)) = next.get("input") {
        let mut input: Vec<Value> = src
            .iter()
            .filter_map(|item| match item {
                Value::Object(obj) => (!is_replayed_or_unsupported_input_item(obj) && !is_empty_message_item(obj)).then(|| item.clone()),
                other => truthy(other).then(|| other.clone()),
            })
            .collect();
        // xAI는 input의 `developer`·`system` 역할을 거절한다. 최상위 `instructions`로 옮긴다.
        let mut instruction_parts: Vec<String> = Vec::new();
        input.retain(|item| {
            let role = item.get("role").and_then(Value::as_str);
            if !matches!(role, Some("developer") | Some("system")) {
                return true;
            }
            let text = js_trim(&text_from_content(item.get("content").unwrap_or(&Value::Null))).to_string();
            if !text.is_empty() {
                instruction_parts.push(text);
            }
            false
        });
        if !instruction_parts.is_empty() {
            let existing = next.get("instructions").and_then(Value::as_str).unwrap_or("").to_string();
            let merged: Vec<String> = std::iter::once(existing).chain(instruction_parts).filter(|p| !p.is_empty()).collect();
            next.insert("instructions".into(), json!(merged.join("\n\n")));
        }
        let normalized = normalize_image_parts(&Value::Array(input), cwd)?;
        let rewritten = rewrite_function_call_output(normalized.as_array().cloned().unwrap_or_default());
        next.insert("input".into(), Value::Array(rewritten));
    }

    // response_format → text.format
    if next.get("response_format").is_some_and(truthy) {
        if !next.get("text").is_some_and(truthy) {
            let format = next["response_format"].clone();
            next.insert("text".into(), json!({"format": format}));
        }
        next.shift_remove("response_format");
    }

    // 추론 강도
    if supports_reasoning_effort(model_id) {
        if let Some(Value::Object(reasoning)) = next.get("reasoning") {
            let effort = normalize_reasoning_effort(model_id, reasoning.get("effort"));
            // 원본 그대로: summary가 있으면 `{effort}`만, 없으면 `{...reasoning, effort}`.
            let mut out = if reasoning.contains_key("summary") { Map::new() } else { reasoning.clone() };
            match effort {
                Some(e) => {
                    out.insert("effort".into(), e);
                }
                None => {
                    out.shift_remove("effort");
                }
            }
            next.insert("reasoning".into(), Value::Object(out));
        }
    } else {
        next.shift_remove("reasoning");
        next.shift_remove("reasoningEffort");
    }

    if let Some(Value::Array(include)) = next.get("include") {
        let kept: Vec<Value> = include.iter().filter(|i| i.as_str() != Some("reasoning.encrypted_content")).cloned().collect();
        if kept.is_empty() {
            next.shift_remove("include");
        } else {
            next.insert("include".into(), Value::Array(kept));
        }
    }

    for key in ["prompt_cache_retention", "parallel_tool_calls", "store", "metadata", "user", "service_tier", "truncation"] {
        next.shift_remove(key);
    }

    if let Some(id) = session_id.filter(|s| !s.is_empty())
        && !next.get("prompt_cache_key").is_some_and(truthy)
    {
        next.insert("prompt_cache_key".into(), json!(id));
    }
    Ok(())
}

/// `before_provider_request` 핸들러 자리: 본문이 객체일 때만 정리하고 오류는 삼킨다.
pub fn sanitize_request_body(body: &mut Value, model_id: &str, session_id: Option<&str>) {
    let Value::Object(map) = body else { return };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let _ = sanitize_payload(map, model_id, session_id, &cwd);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |n| pairs.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string())
    }

    #[test]
    fn 기본_주소는_재정의가_없으면_cli_chat_proxy다() {
        assert_eq!(base_url(&env_of(&[])), "https://cli-chat-proxy.grok.com/v1");
        assert!(!base_url_override_ignored(&env_of(&[])));
    }

    #[test]
    fn 허용_호스트_재정의는_따르고_끝의_슬래시를_뗀다() {
        let env = env_of(&[("GJC_GROK_CLI_BASE_URL", " https://CLI-CHAT-PROXY.grok.com/v2/// ")]);
        assert_eq!(base_url(&env), "https://CLI-CHAT-PROXY.grok.com/v2");
        assert!(!base_url_override_ignored(&env));
    }

    #[test]
    fn 안전하지_않은_재정의는_옵트인이_없으면_무시한다() {
        let env = env_of(&[("GROK_CLI_BASE_URL", "http://127.0.0.1:9/v1")]);
        assert_eq!(base_url(&env), DEFAULT_BASE_URL);
        assert!(base_url_override_ignored(&env));
        let env = env_of(&[("GROK_CLI_BASE_URL", "http://127.0.0.1:9/v1/"), ("GJC_GROK_CLI_ALLOW_UNSAFE_BASE_URL", "1")]);
        assert_eq!(base_url(&env), "http://127.0.0.1:9/v1");
        assert!(!base_url_override_ignored(&env));
        // http는 허용 호스트여도 안전하지 않다. 옵트인이 `1`이 아니면 무시한다.
        let env = env_of(&[("GJC_GROK_CLI_BASE_URL", "http://cli-chat-proxy.grok.com/v1"), ("GJC_GROK_CLI_ALLOW_UNSAFE_BASE_URL", "true")]);
        assert_eq!(base_url(&env), DEFAULT_BASE_URL);
    }

    #[test]
    fn 최소_버전은_426_본문에서_배우고_내려가지_않는다() {
        reset_version_cache();
        assert_eq!(client_version(), "1.0.13");
        let body = "Your Grok CLI version (1.0.13) is outdated. Please update to version 1.0.20 or later.";
        assert_eq!(parse_minimum_version_from_426(body).as_deref(), Some("1.0.20"));
        assert_eq!(retry_version_for_426(body, "1.0.13").as_deref(), Some("1.0.20"));
        assert_eq!(client_version(), "1.0.20");
        // 더 낮은 최소는 내려가지 않는다. 처음 보낸 값과 배운 값이 같으면 재시도하지 않는다.
        assert_eq!(update_version_from_error("update to version 1.0.15 or later"), "1.0.20");
        assert_eq!(retry_version_for_426(body, "1.0.20"), None);
        assert_eq!(retry_version_for_426("nothing", "1.0.13"), None);
        assert!(is_version_greater("1.10.0", "1.9.9") && !is_version_greater("1.0", "1.0.0"));
        reset_version_cache();
    }

    #[test]
    fn 모델_표와_추론_강도_상한() {
        let ids: Vec<String> = resolve_models_from(&[]).into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["grok-composer-2.5-fast", "grok-build", "grok-4.3", "grok-4.6", "grok-4.5", "grok-4.20-0309-reasoning", "grok-4.20-0309-non-reasoning", "grok-4.20-multi-agent-0309"]);
        assert_eq!(max_reasoning_effort("grok-4.6"), Some(Effort::Xhigh));
        assert_eq!(max_reasoning_effort("xai/grok-4.5-latest"), Some(Effort::High));
        assert_eq!(max_reasoning_effort("grok-build-latest"), Some(Effort::High));
        assert_eq!(max_reasoning_effort("grok-4.20-multi-agent-0309"), Some(Effort::Xhigh));
        assert_eq!(max_reasoning_effort("grok-build"), None);
        assert_eq!(max_reasoning_effort("grok-4.5x"), None);
        assert!(supports_reasoning_effort("grok-4.3") && !supports_reasoning_effort("grok-build") && !supports_reasoning_effort("grok-4.20-0309-non-reasoning"));
    }

    #[test]
    fn 환경_목록은_표를_거르고_모르는_id에_기본값을_준다() {
        let m = resolve_models_from(&["grok-4.6-latest".into(), "custom-x".into(), "grok-4.5".into()]);
        assert_eq!((m[0].id.as_str(), m[0].name.as_str(), m[0].context_window), ("grok-4.6-latest", "Grok 4.6", 500_000));
        assert_eq!((m[1].name.as_str(), m[1].input.clone(), m[1].context_window, m[1].reasoning), ("custom-x", vec!["text"], 1_000_000, true));
        assert_eq!(m[2].id, "grok-4.5");
    }

    fn run(body: Value, model_id: &str, session: Option<&str>) -> Value {
        let mut v = body;
        sanitize_payload(v.as_object_mut().unwrap(), model_id, session, Path::new(".")).unwrap();
        v
    }

    #[test]
    fn 정리는_system_developer를_instructions로_옮기고_금지_필드를_뗀다() {
        let out = run(
            json!({"model": "m", "input": [
                {"role": "developer", "content": [{"type": "input_text", "text": " 규칙 "}]},
                {"type": "reasoning", "id": "rs"},
                {"role": "user", "content": ""},
                {"role": "user", "content": [{"type": "input_text", "text": "안녕"}]},
                {"type": "message", "role": "assistant", "encrypted_content": "x", "content": []},
                {"role": "system", "content": "시스템"}
            ], "instructions": "앞", "store": false, "parallel_tool_calls": true, "include": ["reasoning.encrypted_content"], "user": "u", "reasoning": {"effort": "xhigh", "summary": "auto"}}),
            "grok-build",
            Some("sess-1"),
        );
        assert_eq!(out["instructions"], json!("앞\n\n규칙\n\n시스템"));
        assert_eq!(out["input"], json!([{"role": "user", "content": [{"type": "input_text", "text": "안녕"}]}]));
        for k in ["store", "parallel_tool_calls", "include", "user", "reasoning"] {
            assert!(out.get(k).is_none(), "{k}");
        }
        assert_eq!(out["prompt_cache_key"], json!("sess-1"));
    }

    #[test]
    fn 추론_강도는_상한으로_내리고_summary가_있으면_effort만_남긴다() {
        let out = run(json!({"input": [], "reasoning": {"effort": "xhigh", "summary": "auto"}}), "grok-4.5", None);
        assert_eq!(out["reasoning"], json!({"effort": "high"}));
        let out = run(json!({"input": [], "reasoning": {"effort": "minimal", "other": 1}}), "grok-4.6", None);
        assert_eq!(out["reasoning"], json!({"effort": "low", "other": 1}));
        // 이미 있는 prompt_cache_key는 덮지 않는다.
        let out = run(json!({"input": [], "prompt_cache_key": "k"}), "grok-4.6", Some("s"));
        assert_eq!(out["prompt_cache_key"], json!("k"));
    }

    #[test]
    fn 함수_호출_출력의_이미지는_사용자_메시지로_옮긴다() {
        let img = json!({"type": "input_image", "image_url": "https://x/y.png"});
        let out = run(
            json!({"input": [{"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "결과"}, img.clone(), img.clone()]}, {"type": "function_call_output", "call_id": "c2", "output": []}]}),
            "grok-build",
            None,
        );
        let input = out["input"].as_array().unwrap();
        assert_eq!(input[0]["output"], json!("결과"));
        assert_eq!(input[1]["role"], json!("user"));
        assert_eq!(input[1]["content"][0]["text"], json!("The previous tool result (c1) included 2 images. Use the attached images as the visual output from that tool."));
        assert_eq!(input[1]["content"][1]["detail"], json!("auto"));
        assert_eq!(input[2]["output"], json!("(tool returned no text output)"));
    }

    #[test]
    fn 이미지_형태를_input_image로_맞춘다_없는_파일은_오류() {
        let out = run(json!({"input": [{"role": "user", "content": [{"type": "image", "data": "QUJD", "mimeType": "image/png"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,QQ==", "detail": "high"}}]}], "response_format": {"type": "json_object"}}), "grok-build", None);
        let parts = &out["input"][0]["content"];
        assert_eq!(parts[0], json!({"type": "input_image", "image_url": "data:image/png;base64,QUJD", "detail": "auto"}));
        assert_eq!(parts[1], json!({"type": "input_image", "image_url": "data:image/png;base64,QQ==", "detail": "high"}));
        assert_eq!(out["text"], json!({"format": {"type": "json_object"}}));
        assert!(out.get("response_format").is_none());

        let mut v = json!({"input": [{"role": "developer", "content": "규칙"}, {"role": "user", "content": [{"type": "input_image", "image_url": "no-such-file.png"}]}]});
        let err = sanitize_payload(v.as_object_mut().unwrap(), "grok-build", None, Path::new(".")).unwrap_err();
        assert_eq!(err, "Image file does not exist or is not a valid URL: no-such-file.png");
        // 던지기 전의 변경(instructions 병합)은 남고 input은 그대로다.
        assert_eq!(v["instructions"], json!("규칙"));
        assert_eq!(v["input"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn 셸_인용과_경로_이스케이프를_푼다() {
        assert_eq!(strip_shell_quotes("  'a b' "), "a b");
        assert_eq!(unescape_shell_path(r"/tmp/a\ b\(1\).png"), "/tmp/a b(1).png");
        assert_eq!(file_url_to_path("file:///tmp/a%20b.png"), Some(PathBuf::from("/tmp/a b.png")));
        assert_eq!(file_url_to_path("file://host/tmp/a"), None);
        assert_eq!(file_url_to_path("file:///tmp/a%2Fb"), None);
    }
}

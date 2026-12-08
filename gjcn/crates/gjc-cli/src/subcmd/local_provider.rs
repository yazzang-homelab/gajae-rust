//! `gjc local-provider [status|diagnose|discover|models|smoke]` — 원본 `commands/local-provider.ts`와 `cli/local-provider-smoke.ts`.
//!
//! `models.yml`의 `providers.local.openaiCompat`(이미 띄워 둔 로컬 OpenAI 호환 서버)를 설정을 바꾸지 않고 진단한다:
//! 설정 확인 → `GET /v1/models` → (선택) 스트리밍 `POST /v1/chat/completions` 한 번. 실패는 범주(auth·timeout·not_ready·oom·…)와
//! 고칠 방법으로 알린다. 문구·JSON 키 순서·종료 코드(실패 1)는 원본과 같다.
//!
//! 원본과 다를 수밖에 없는 곳: 전송 오류 원문(`error`)은 연결 실패·시간 초과만 Bun `fetch` 글로 맞추고 나머지는 reqwest 글이다.
//! 스트림 청크 수는 네트워크가 나눈 대로 센다(원본도 같은 셈이지만 런타임마다 나뉘는 크기가 다르다).

use std::time::Duration;

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, chalk, parse};
use futures::StreamExt;
use gjc_session::Paths;
use serde_json::{Map, Value, json};

const ACTIONS: [&str; 5] = ["status", "diagnose", "discover", "models", "smoke"];
const DEFAULT_TIMEOUT_MS: u64 = 3000;
const DEFAULT_SMOKE_PROMPT: &str = "Reply with ok.";
const CONNECT_FAILED: &str = "Unable to connect. Is the computer able to access the url?";
const TIMED_OUT: &str = "The operation timed out.";

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("local-provider", "Diagnose configured local OpenAI-compatible providers");
    d.args = vec![ArgDef::new("action", "Action").options(&ACTIONS)];
    d.flags = vec![
        FlagDef::string("model", "Model id to use for smoke (otherwise uses the first /models id)"),
        FlagDef::string("models-path", "Override models config path"),
        FlagDef::integer("timeout-ms", "Request timeout in milliseconds"),
        FlagDef::boolean("smoke", "Run optional streaming chat smoke during status/diagnose"),
        FlagDef::boolean("json", "Output JSON"),
    ];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let action = parsed.arg("action").unwrap_or("status").to_string();
    let args = Args {
        model: parsed.flag_str("model").map(str::to_string),
        models_path: parsed.flag_str("models-path").map(str::to_string),
        timeout_ms: parsed.flag_int("timeout-ms").filter(|n| *n > 0).map_or(DEFAULT_TIMEOUT_MS, |n| n as u64),
        smoke: parsed.flag_bool("smoke") == Some(true),
        json: parsed.flag_bool("json") == Some(true),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            io.eprintln(&chalk::red(&e.to_string()));
            io.code = 1;
            return Ok(());
        }
    };
    match action.as_str() {
        "status" | "diagnose" => {
            let result = runtime.block_on(status(&args));
            print_status(io, &args, &result);
        }
        "discover" | "models" => {
            let result = runtime.block_on(discover(&args));
            print_discover(io, &args, &result);
        }
        _ => {
            let result = runtime.block_on(smoke(&args));
            print_smoke(io, &args, &result);
        }
    }
    Ok(())
}

struct Args {
    model: Option<String>,
    models_path: Option<String>,
    timeout_ms: u64,
    smoke: bool,
    json: bool,
}

struct LocalConfig {
    base_url: String,
    api_key: Option<String>,
}

/// 원본 `ClassifiedFailure`·설정 실패. 필드 순서가 JSON 키 순서다(`category, httpStatus, message, action, error`).
struct Failure {
    category: &'static str,
    http_status: Option<u16>,
    message: String,
    action: String,
    error: Option<String>,
}

impl Failure {
    fn write_into(&self, o: &mut Map<String, Value>) {
        o.insert("category".into(), json!(self.category));
        if let Some(s) = self.http_status {
            o.insert("httpStatus".into(), json!(s));
        }
        o.insert("message".into(), json!(self.message));
        o.insert("action".into(), json!(self.action));
        if let Some(e) = &self.error {
            o.insert("error".into(), json!(e));
        }
    }
}

/// 원본 `LocalProviderDiagnosticCheck`. 직렬화 순서: `name, status`, 그 뒤 성공이면 `message`, 실패면 펼친 `Failure`.
struct Check {
    name: &'static str,
    status: &'static str,
    body: CheckBody,
}

enum CheckBody {
    Plain { message: String, action: Option<String> },
    Failed(Failure),
    /// 설정 단계 실패(원본은 `message, error, category, action` 순서로 적는다).
    Config(Failure),
}

impl Check {
    fn ok(name: &'static str, message: String) -> Self {
        Check { name, status: "ok", body: CheckBody::Plain { message, action: None } }
    }
    fn skipped(name: &'static str, message: &str, action: Option<&str>) -> Self {
        Check { name, status: "skipped", body: CheckBody::Plain { message: message.into(), action: action.map(Into::into) } }
    }
    fn error(name: &'static str, f: Failure) -> Self {
        Check { name, status: "error", body: CheckBody::Failed(f) }
    }
    fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("name".into(), json!(self.name));
        o.insert("status".into(), json!(self.status));
        match &self.body {
            CheckBody::Plain { message, action } => {
                o.insert("message".into(), json!(message));
                if let Some(a) = action {
                    o.insert("action".into(), json!(a));
                }
            }
            CheckBody::Failed(f) => f.write_into(&mut o),
            CheckBody::Config(f) => {
                o.insert("message".into(), json!(f.message));
                if let Some(e) = &f.error {
                    o.insert("error".into(), json!(e));
                }
                o.insert("category".into(), json!(f.category));
                o.insert("action".into(), json!(f.action));
            }
        }
        Value::Object(o)
    }
    fn message(&self) -> &str {
        match &self.body {
            CheckBody::Plain { message, .. } => message,
            CheckBody::Failed(f) | CheckBody::Config(f) => &f.message,
        }
    }
    fn failure(&self) -> Option<&Failure> {
        match &self.body {
            CheckBody::Failed(f) | CheckBody::Config(f) => Some(f),
            CheckBody::Plain { .. } => None,
        }
    }
    fn action(&self) -> Option<&str> {
        match &self.body {
            CheckBody::Plain { action, .. } => action.as_deref(),
            CheckBody::Failed(f) | CheckBody::Config(f) => Some(&f.action),
        }
    }
}

/// 원본 `resolveApiKey`: `apiKeyEnv`가 있으면 그 환경 변수, 아니면 `apiKey`를 환경 변수 이름으로 먼저 보고 없으면 글자 그대로.
fn resolve_api_key(api_key: Option<&str>, api_key_env: Option<&str>) -> Option<String> {
    if let Some(name) = api_key_env.filter(|s| !s.is_empty()) {
        return std::env::var(name).ok();
    }
    let key = api_key.filter(|s| !s.is_empty())?;
    Some(std::env::var(key).unwrap_or_else(|_| key.to_string()))
}

/// 원본 `normalizeOpenAICompatBaseUrl`: 끝 `/`를 떼고 `/v1`로 끝나게 한다(쿼리·조각은 버린다).
fn normalize_base_url(base_url: &str) -> String {
    let with_v1 = |path: &str| {
        let trimmed = path.trim_end_matches('/');
        if trimmed.ends_with("/v1") { trimmed.to_string() } else { format!("{trimmed}/v1") }
    };
    match url::Url::parse(base_url) {
        Ok(u) => {
            let host = match (u.host_str(), u.port()) {
                (Some(h), Some(p)) => format!("{h}:{p}"),
                (Some(h), None) => h.to_string(),
                (None, _) => String::new(),
            };
            format!("{}://{host}{}", u.scheme(), with_v1(u.path()))
        }
        Err(_) => with_v1(base_url),
    }
}

/// 원본 `readLocalConfig`. 설정을 읽을 수 없거나 `openaiCompat.baseUrl`이 없으면 설정 실패.
fn read_local_config(models_path: Option<&str>) -> Result<LocalConfig, Failure> {
    let path = match models_path {
        Some(p) => std::path::PathBuf::from(p),
        None => match Paths::from_env() {
            Ok(p) => p.models_yml(),
            Err(e) => {
                return Err(Failure { category: "configuration", http_status: None, message: "Failed to load models config.".into(), action: "Fix the models config file syntax, then retry the local-provider diagnostic.".into(), error: Some(e) });
            }
        },
    };
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut root = Value::Null;
    if !text.trim().is_empty() {
        let env = Paths::from_env().map(|p| gjc_session::models::CredentialEnv::from_paths(&p)).unwrap_or_default();
        if let Err(e) = gjc_session::models::parse_models_yml(&text, &env) {
            return Err(Failure {
                category: "configuration",
                http_status: None,
                message: "Failed to load models config.".into(),
                action: "Fix the models config file syntax, then retry the local-provider diagnostic.".into(),
                error: Some(e),
            });
        }
        root = serde_yaml_ng::from_str(&text).unwrap_or(Value::Null);
    }
    let compat = root.pointer("/providers/local/openaiCompat");
    let base_url = compat.and_then(|c| c.get("baseUrl")).and_then(Value::as_str).filter(|s| !s.is_empty());
    let Some(base_url) = base_url else {
        return Err(Failure {
            category: "configuration",
            http_status: None,
            message: format!("No local OpenAI-compatible endpoint configured. Add providers.local.openaiCompat.baseUrl to {}.", path.display()),
            action: "Configure providers.local.openaiCompat.baseUrl for the local server you already run.".into(),
            error: None,
        });
    };
    let field = |k: &str| compat.and_then(|c| c.get(k)).and_then(Value::as_str);
    Ok(LocalConfig { base_url: normalize_base_url(base_url), api_key: resolve_api_key(field("apiKey"), field("apiKeyEnv")) })
}

fn subject(context: &str) -> &'static str {
    if context == "models" { "GET /v1/models" } else { "Streaming chat smoke" }
}

fn looks_like(text: &str, needles: &[&str]) -> bool {
    let lower = text.to_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

const OOM_NEEDLES: [&str; 4] = ["out of memory", "oom", "cuda out", "insufficient memory"];

/// 원본 `classifyHttpFailure`.
fn classify_http(context: &str, status: u16, body: &str) -> Failure {
    let error = Some(if body.is_empty() { format!("HTTP {status}") } else { format!("HTTP {status}: {body}") });
    let who = subject(context);
    if status == 401 || status == 403 {
        return Failure {
            category: "auth",
            http_status: Some(status),
            message: format!("{who} authentication failed."),
            action: "Check providers.local.openaiCompat.apiKey/apiKeyEnv, or remove auth if the local server does not require it.".into(),
            error,
        };
    }
    if looks_like(body, &OOM_NEEDLES) {
        return Failure {
            category: "oom",
            http_status: Some(status),
            message: format!("{who} reported an out-of-memory condition."),
            action: "Free GPU/CPU memory, lower the model/context size, or unload another model before retrying.".into(),
            error,
        };
    }
    if matches!(status, 408 | 409 | 425 | 429 | 503 | 504) || looks_like(body, &["loading", "warming", "not ready", "initializing", "starting", "model is loading"]) {
        return Failure {
            category: "not_ready",
            http_status: Some(status),
            message: format!("{who} reached the server, but it is not ready."),
            action: "Wait for the local server/model load to finish, verify the selected model is loaded, then retry.".into(),
            error,
        };
    }
    Failure {
        category: "http_error",
        http_status: Some(status),
        message: format!("{who} returned HTTP {status}."),
        action: "Check the local server logs and confirm the configured base URL points at an OpenAI-compatible /v1 endpoint.".into(),
        error,
    }
}

/// 던져진 오류. 시간 초과는 원본 `TimeoutError`, 나머지는 원문으로 분류한다(원본 `classifyThrownFailure`).
enum Thrown {
    Timeout,
    Message(String),
}

fn classify_thrown(context: &str, thrown: &Thrown, timeout_ms: u64) -> Failure {
    let who = subject(context);
    let message = match thrown {
        Thrown::Timeout => TIMED_OUT.to_string(),
        Thrown::Message(m) => m.clone(),
    };
    if matches!(thrown, Thrown::Timeout) || message.to_lowercase().contains("abort") {
        return Failure {
            category: "timeout",
            http_status: None,
            message: format!("{who} timed out after {timeout_ms}ms."),
            action: "Confirm the local server is running and responsive; if it is loading a model, retry after it is ready or pass a slightly larger --timeout-ms.".into(),
            error: Some(message),
        };
    }
    if looks_like(&message, &["connection refused", "econnrefused", "couldn't connect", "failed to connect", "connection reset", "enotfound", "fetch failed"]) {
        return Failure {
            category: "unreachable",
            http_status: None,
            message: format!("{who} could not reach the configured endpoint."),
            action: "Start the local OpenAI-compatible server or update providers.local.openaiCompat.baseUrl to the listening host/port.".into(),
            error: Some(message),
        };
    }
    if looks_like(&message, &OOM_NEEDLES) {
        return Failure {
            category: "oom",
            http_status: None,
            message: format!("{who} reported an out-of-memory condition."),
            action: "Free GPU/CPU memory, lower the model/context size, or unload another model before retrying.".into(),
            error: Some(message),
        };
    }
    Failure {
        category: "http_error",
        http_status: None,
        message: format!("{who} failed."),
        action: "Check the local server logs and retry the diagnostic after the endpoint is healthy.".into(),
        error: Some(message),
    }
}

fn malformed(error: String) -> Failure {
    Failure {
        category: "malformed_response",
        http_status: None,
        message: "GET /v1/models returned a malformed OpenAI-compatible response.".into(),
        action: "Confirm the endpoint serves OpenAI-compatible JSON shaped like { data: [{ id: string }] } at /v1/models.".into(),
        error: Some(error),
    }
}

/// 전송 오류를 Bun `fetch` 글로 맞춘다(연결 실패만 같은 글이 있다).
fn transport(e: &reqwest::Error) -> Thrown {
    if e.is_timeout() {
        Thrown::Timeout
    } else if e.is_connect() {
        Thrown::Message(CONNECT_FAILED.into())
    } else {
        Thrown::Message(e.to_string())
    }
}

fn request(client: &reqwest::Client, method: reqwest::Method, url: String, api_key: Option<&str>) -> reqwest::RequestBuilder {
    let mut r = client.request(method, url).header("Content-Type", "application/json");
    if let Some(k) = api_key {
        r = r.header("Authorization", format!("Bearer {k}"));
    }
    r
}

/// 원본 `responsePreview`: 본문 앞 500자.
async fn preview(response: reqwest::Response) -> String {
    let text = response.text().await.unwrap_or_default();
    text.chars().take(500).collect()
}

/// 원본 `extractModelIds`: `data[].id`를 다듬어 겹침 없이 정렬한다.
fn extract_model_ids(payload: &Value) -> Result<Vec<String>, String> {
    let Value::Object(o) = payload else { return Err("/models response was not a JSON object".into()) };
    let Some(Value::Array(items)) = o.get("data") else { return Err("/models response did not include a data array".into()) };
    let mut models: Vec<String> = items.iter().filter_map(|i| i.get("id").and_then(Value::as_str)).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    if models.is_empty() {
        return Err("/models returned no model ids".into());
    }
    // 원본 `localeCompare`: 대소문자를 먼저 무시하고, 같으면 소문자가 앞선다.
    models.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a)));
    models.dedup();
    Ok(models)
}

enum ModelsOutcome {
    Ok(Vec<String>),
    Http(u16, String),
    BadJson(String),
    BadShape(String),
    Thrown(Thrown),
}

async fn fetch_models(client: &reqwest::Client, config: &LocalConfig, timeout_ms: u64) -> ModelsOutcome {
    let work = async {
        let response = match request(client, reqwest::Method::GET, format!("{}/models", config.base_url), config.api_key.as_deref()).send().await {
            Ok(r) => r,
            Err(e) => return ModelsOutcome::Thrown(transport(&e)),
        };
        let status = response.status();
        if !status.is_success() {
            return ModelsOutcome::Http(status.as_u16(), preview(response).await);
        }
        let bytes = match response.bytes().await {
            Ok(b) => b,
            Err(e) => return ModelsOutcome::Thrown(transport(&e)),
        };
        let payload: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return ModelsOutcome::BadJson(format!("Failed to parse /models JSON: {e}")),
        };
        match extract_model_ids(&payload) {
            Ok(models) => ModelsOutcome::Ok(models),
            Err(e) => ModelsOutcome::BadShape(e),
        }
    };
    tokio::time::timeout(Duration::from_millis(timeout_ms), work).await.unwrap_or(ModelsOutcome::Thrown(Thrown::Timeout))
}

/// 원본 `diagnoseLocalModels`.
async fn diagnose_models(client: &reqwest::Client, config: &LocalConfig, timeout_ms: u64) -> (Vec<String>, Check) {
    match fetch_models(client, config, timeout_ms).await {
        ModelsOutcome::Ok(models) => {
            let n = models.len();
            let check = Check::ok("models", format!("GET /v1/models succeeded and returned {n} model{}.", if n == 1 { "" } else { "s" }));
            (models, check)
        }
        ModelsOutcome::Http(status, body) => (Vec::new(), Check::error("models", classify_http("models", status, &body))),
        ModelsOutcome::BadJson(e) | ModelsOutcome::BadShape(e) => (Vec::new(), Check::error("models", malformed(e))),
        ModelsOutcome::Thrown(t) => (Vec::new(), Check::error("models", classify_thrown("models", &t, timeout_ms))),
    }
}

/// 원본 `discoverFirstModel`: 실패는 던진 글로 돌려준다(HTTP 실패는 `HTTP n: 본문`).
async fn discover_first_model(client: &reqwest::Client, config: &LocalConfig, timeout_ms: u64) -> Result<String, Thrown> {
    match fetch_models(client, config, timeout_ms).await {
        ModelsOutcome::Ok(models) => Ok(models.into_iter().next().unwrap_or_default()),
        ModelsOutcome::Http(status, body) => Err(Thrown::Message(classify_http("models", status, &body).error.unwrap_or_default())),
        ModelsOutcome::BadJson(e) => Err(Thrown::Message(e)),
        ModelsOutcome::BadShape(e) if e == "/models returned no model ids" => Err(Thrown::Message("/models returned no model ids; pass --model explicitly".into())),
        ModelsOutcome::BadShape(e) => Err(Thrown::Message(e)),
        ModelsOutcome::Thrown(t) => Err(t),
    }
}

/// 원본 `diagnoseChatStream`: 스트리밍 채팅 한 번을 보내 본문 청크가 오는지 본다.
async fn diagnose_chat_stream(client: &reqwest::Client, config: &LocalConfig, model: &str, timeout_ms: u64) -> Check {
    enum Outcome {
        Chunks(usize),
        Http(u16, String),
        Thrown(Thrown),
    }
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": DEFAULT_SMOKE_PROMPT}],
        "stream": true,
        "max_tokens": 16,
    });
    let work = async {
        let response = match request(client, reqwest::Method::POST, format!("{}/chat/completions", config.base_url), config.api_key.as_deref()).body(body.to_string()).send().await {
            Ok(r) => r,
            Err(e) => return Outcome::Thrown(transport(&e)),
        };
        let status = response.status();
        if !status.is_success() {
            return Outcome::Http(status.as_u16(), preview(response).await);
        }
        let mut stream = response.bytes_stream();
        let mut chunks = 0;
        while let Some(item) = stream.next().await {
            match item {
                Ok(b) if !b.is_empty() => chunks += 1,
                Ok(_) => {}
                Err(e) => return Outcome::Thrown(transport(&e)),
            }
        }
        Outcome::Chunks(chunks)
    };
    match tokio::time::timeout(Duration::from_millis(timeout_ms), work).await.unwrap_or(Outcome::Thrown(Thrown::Timeout)) {
        Outcome::Chunks(0) => Check::error(
            "chat_stream",
            Failure {
                category: "empty_response",
                http_status: None,
                message: "Streaming chat smoke reached the server but returned no body chunks.".into(),
                action: "Check whether the selected model supports streaming chat completions and inspect the local server logs.".into(),
                error: None,
            },
        ),
        Outcome::Chunks(n) => Check::ok("chat_stream", format!("Streaming chat smoke succeeded for {model} ({n} chunk{}).", if n == 1 { "" } else { "s" })),
        Outcome::Http(status, body) => Check::error("chat_stream", classify_http("chat_stream", status, &body)),
        Outcome::Thrown(t) => Check::error("chat_stream", classify_thrown("chat_stream", &t, timeout_ms)),
    }
}

struct StatusResult {
    ok: bool,
    base_url: Option<String>,
    model: Option<String>,
    models: Vec<String>,
    checks: Vec<Check>,
}

/// 원본 `runLocalProviderStatus`.
async fn status(args: &Args) -> StatusResult {
    let config = match read_local_config(args.models_path.as_deref()) {
        Ok(c) => c,
        Err(f) => {
            let checks = vec![Check { name: "config", status: "error", body: CheckBody::Config(f) }];
            return StatusResult { ok: false, base_url: None, model: None, models: Vec::new(), checks };
        }
    };
    let client = gjc_ai::loopback_transport::discovery_client_for_url(&config.base_url);
    let mut checks = vec![Check::ok("config", "Found providers.local.openaiCompat without mutating config.".into())];
    let (models, models_check) = diagnose_models(&client, &config, args.timeout_ms).await;
    let models_ok = models_check.status == "ok";
    checks.push(models_check);
    let mut model = args.model.as_deref().map(str::trim).map(str::to_string);
    let should_smoke = args.smoke || model.as_deref().is_some_and(|m| !m.is_empty());
    if !should_smoke {
        checks.push(Check::skipped("chat_stream", "Streaming chat smoke skipped; pass --smoke or --model to run it.", None));
    } else if !models_ok {
        checks.push(Check::skipped("chat_stream", "Streaming chat smoke skipped because GET /v1/models did not pass.", Some("Fix the /v1/models diagnostic first, then retry with --smoke or --model.")));
    } else {
        if model.as_deref().is_none_or(str::is_empty) {
            model = models.first().cloned();
        }
        match model.as_deref() {
            None | Some("") => checks.push(Check::skipped("chat_stream", "Streaming chat smoke skipped because no model id was available.", Some("Pass --model with a loaded local model id."))),
            Some(m) => checks.push(diagnose_chat_stream(&client, &config, m, args.timeout_ms).await),
        }
    }
    let ok = checks.iter().all(|c| c.status != "error");
    StatusResult { ok, base_url: Some(config.base_url), model, models, checks }
}

fn status_message(ok: bool) -> &'static str {
    if ok { "Local provider diagnostics passed." } else { "Local provider diagnostics failed." }
}

fn print_status(io: &mut Io, args: &Args, r: &StatusResult) {
    if args.json {
        let mut o = Map::new();
        o.insert("ok".into(), json!(r.ok));
        o.insert("provider".into(), json!("local"));
        if let Some(b) = &r.base_url {
            o.insert("baseUrl".into(), json!(b));
        }
        // 원본은 `model`이 `undefined`면 키를 빼고, 빈 문자열이면 남긴다.
        if let Some(m) = &r.model {
            o.insert("model".into(), json!(m));
        }
        o.insert("models".into(), json!(r.models));
        o.insert("checks".into(), Value::Array(r.checks.iter().map(Check::to_json).collect()));
        o.insert("message".into(), json!(status_message(r.ok)));
        io.println(&serde_json::to_string_pretty(&Value::Object(o)).unwrap_or_default());
    } else {
        let mut text = String::new();
        let head = if r.ok { chalk::green("ok") } else { chalk::red("error") };
        text.push_str(&format!("{head} {}\n", status_message(r.ok)));
        let model = r.model.as_deref().filter(|m| !m.is_empty()).map(|m| format!(" model={m}")).unwrap_or_default();
        text.push_str(&format!("{}\n", chalk::dim(&format!("provider=local endpoint={}{model}", r.base_url.as_deref().unwrap_or("<unknown>")))));
        for check in &r.checks {
            let label = match check.status {
                "ok" => chalk::green("ok"),
                "skipped" => chalk::yellow("skip"),
                _ => chalk::red("error"),
            };
            let suffix = check.failure().map(|f| chalk::dim(&format!(" [{}]", f.category))).unwrap_or_default();
            text.push_str(&format!("{label} {}: {}{suffix}\n", check.name, check.message()));
            if let Some(e) = check.failure().and_then(|f| f.error.as_deref()) {
                text.push_str(&format!("{}\n", chalk::dim(&format!("  {e}"))));
            }
            if let Some(a) = check.action() {
                text.push_str(&format!("{}\n", chalk::dim(&format!("  action: {a}"))));
            }
        }
        if !r.models.is_empty() {
            text.push_str(&format!("{}\n", chalk::dim(&format!("models: {}", r.models.join(", ")))));
        }
        if r.ok { io.print(&text) } else { io.eprint(&text) }
    }
    if !r.ok {
        io.code = 1;
    }
}

struct DiscoverResult {
    base_url: Option<String>,
    models: Vec<String>,
    outcome: Result<(), Failure>,
}

/// 원본 `runLocalProviderDiscover`.
async fn discover(args: &Args) -> DiscoverResult {
    let config = match read_local_config(args.models_path.as_deref()) {
        Ok(c) => c,
        Err(f) => return DiscoverResult { base_url: None, models: Vec::new(), outcome: Err(f) },
    };
    let client = gjc_ai::loopback_transport::discovery_client_for_url(&config.base_url);
    let (models, check) = diagnose_models(&client, &config, args.timeout_ms).await;
    match check.body {
        CheckBody::Failed(f) => DiscoverResult {
            base_url: Some(config.base_url),
            models: Vec::new(),
            outcome: Err(Failure { message: "Local provider model discovery failed.".into(), ..f }),
        },
        _ => DiscoverResult { base_url: Some(config.base_url), models, outcome: Ok(()) },
    }
}

fn discovered_message(n: usize) -> String {
    format!("Discovered {n} model{}.", if n == 1 { "" } else { "s" })
}

fn print_discover(io: &mut Io, args: &Args, r: &DiscoverResult) {
    if args.json {
        let mut o = Map::new();
        o.insert("ok".into(), json!(r.outcome.is_ok()));
        o.insert("provider".into(), json!("local"));
        if let Some(b) = &r.base_url {
            o.insert("baseUrl".into(), json!(b));
        }
        o.insert("models".into(), json!(r.models));
        match &r.outcome {
            Ok(()) => {
                o.insert("message".into(), json!(discovered_message(r.models.len())));
            }
            Err(f) => {
                o.insert("message".into(), json!(f.message));
                if let Some(e) = &f.error {
                    o.insert("error".into(), json!(e));
                }
                o.insert("category".into(), json!(f.category));
                o.insert("action".into(), json!(f.action));
            }
        }
        io.println(&serde_json::to_string_pretty(&Value::Object(o)).unwrap_or_default());
    } else {
        match &r.outcome {
            Ok(()) => {
                io.println(&format!("{} {}", chalk::green("ok"), discovered_message(r.models.len())));
                io.println(&format!("provider=local baseUrl={}", r.base_url.as_deref().unwrap_or_default()));
                for m in &r.models {
                    io.println(m);
                }
            }
            Err(f) => {
                io.eprintln(&format!("{} {}", chalk::red("error"), f.message));
                io.eprintln(&chalk::dim(&format!("provider=local baseUrl={}", r.base_url.as_deref().unwrap_or("<unknown>"))));
                if let Some(e) = &f.error {
                    io.eprintln(&chalk::dim(e));
                }
                io.eprintln(&chalk::dim(&format!("action: {}", f.action)));
            }
        }
    }
    if r.outcome.is_err() {
        io.code = 1;
    }
}

struct SmokeResult {
    base_url: Option<String>,
    model: Option<String>,
    /// 성공이면 확인 글, 실패면 분류.
    outcome: Result<String, Failure>,
}

/// 원본 `runLocalProviderSmoke`.
async fn smoke(args: &Args) -> SmokeResult {
    let config = match read_local_config(args.models_path.as_deref()) {
        Ok(c) => c,
        Err(f) => return SmokeResult { base_url: None, model: None, outcome: Err(f) },
    };
    let client = gjc_ai::loopback_transport::discovery_client_for_url(&config.base_url);
    let explicit = args.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
    let model = match explicit {
        Some(m) => m,
        None => match discover_first_model(&client, &config, args.timeout_ms).await {
            Ok(m) => m,
            Err(t) => {
                return SmokeResult { base_url: Some(config.base_url), model: args.model.clone(), outcome: Err(classify_thrown("chat_stream", &t, args.timeout_ms)) };
            }
        },
    };
    let check = diagnose_chat_stream(&client, &config, &model, args.timeout_ms).await;
    let outcome = match check.body {
        CheckBody::Failed(f) | CheckBody::Config(f) => Err(f),
        CheckBody::Plain { message, .. } => Ok(message),
    };
    SmokeResult { base_url: Some(config.base_url), model: Some(model), outcome }
}

fn print_smoke(io: &mut Io, args: &Args, r: &SmokeResult) {
    if args.json {
        let mut o = Map::new();
        o.insert("ok".into(), json!(r.outcome.is_ok()));
        if let Some(b) = &r.base_url {
            o.insert("baseUrl".into(), json!(b));
        }
        if let Some(m) = &r.model {
            o.insert("model".into(), json!(m));
        }
        match &r.outcome {
            Ok(message) => {
                o.insert("message".into(), json!(message));
            }
            Err(f) => {
                o.insert("message".into(), json!(f.message));
                if let Some(e) = &f.error {
                    o.insert("error".into(), json!(e));
                }
                o.insert("category".into(), json!(f.category));
                o.insert("action".into(), json!(f.action));
            }
        }
        io.println(&serde_json::to_string_pretty(&Value::Object(o)).unwrap_or_default());
    } else {
        match &r.outcome {
            Ok(message) => {
                io.println(&format!("{} {message}", chalk::green("ok")));
                io.println(&chalk::dim(&format!("endpoint={} model={}", r.base_url.as_deref().unwrap_or_default(), r.model.as_deref().unwrap_or_default())));
            }
            Err(f) => {
                io.eprintln(&format!("{} {}", chalk::red("error"), f.message));
                if r.base_url.is_some() || r.model.as_deref().is_some_and(|m| !m.is_empty()) {
                    io.eprintln(&chalk::dim(&format!("endpoint={} model={}", r.base_url.as_deref().unwrap_or("<unknown>"), r.model.as_deref().unwrap_or("<unset>"))));
                }
                if let Some(e) = &f.error {
                    io.eprintln(&chalk::dim(e));
                }
                io.eprintln(&chalk::dim(&format!("action: {}", f.action)));
            }
        }
    }
    if r.outcome.is_err() {
        io.code = 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_gets_a_single_v1_suffix() {
        assert_eq!(normalize_base_url("http://127.0.0.1:8000/"), "http://127.0.0.1:8000/v1");
        assert_eq!(normalize_base_url("http://127.0.0.1:8000/v1/"), "http://127.0.0.1:8000/v1");
        assert_eq!(normalize_base_url("https://h.example/api?x=1"), "https://h.example/api/v1");
        assert_eq!(normalize_base_url("http://h:80/v1"), "http://h/v1");
    }

    #[test]
    fn http_failures_are_classified_like_the_original() {
        assert_eq!(classify_http("models", 401, "").category, "auth");
        assert_eq!(classify_http("models", 500, "CUDA out of memory").category, "oom");
        assert_eq!(classify_http("chat_stream", 500, "model is loading").category, "not_ready");
        let f = classify_http("chat_stream", 404, "nope");
        assert_eq!((f.category, f.message.as_str(), f.error.as_deref()), ("http_error", "Streaming chat smoke returned HTTP 404.", Some("HTTP 404: nope")));
    }

    #[test]
    fn model_ids_are_trimmed_deduped_and_sorted() {
        let ids = extract_model_ids(&json!({"data": [{"id": " b "}, {"id": "a"}, {"id": "b"}, {"x": 1}]})).unwrap();
        assert_eq!(ids, vec!["a", "b"]);
        assert_eq!(extract_model_ids(&json!({"data": []})).unwrap_err(), "/models returned no model ids");
        assert_eq!(extract_model_ids(&json!([])).unwrap_err(), "/models response was not a JSON object");
    }
}

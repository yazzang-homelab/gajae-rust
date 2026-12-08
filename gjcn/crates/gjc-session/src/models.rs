//! `models.yml` 로딩, 모델 선택자 해석, API 키 해석(계약 §5~§7).
//!
//! 번들 카탈로그(`catalog.rs`)의 가용 모델을 models.yml 모델에 더한다. 자격은 `agent.db`(`sqlite_ro.rs`)·환경·models.yml.
//!
//! 미구현:
//! - 저장된 OAuth 자격증명의 로그인. 모델 목록 새로 고침(models.dev·`models.db`·동적 `/models`)은 `model_manager`가 anthropic·openai와
//!   단순 완성 공급자(groq·mistral 등)만 옮겼다(전용 조회기가 있는 나머지 공급자·로컬 공급자의 `models.db` 행 쓰기는 없다).
//! - 지원하지 않는 API(3종 외)의 모델은 `unsupported()` 목록으로만 남기고 해석 대상에서 제외한다.
//! - `profiles`, `equivalence`, `modelBindings`의 의미 해석(원본 JSON은 `model_bindings()`로 보존),
//!   정규(canonical)/동등(equivalent) id 매칭, `pi/default` 같은 role 별칭 확장, 쉼표 폴백 체인 해석.
//! - 선택자 glob의 문자 클래스(`[...]`)와 `usageOrder` 기반 동점 선호도(대신 openrouter 후순위·짧은 id 우선). 이는 가용 모델에서 푸는 `resolve`·`resolve_cli`
//!   (설정 기본 모델·`--models` 등)의 한계이고, 명시한 `--model`과 브로커 `model.resolve`는 `cli_resolve.rs`가 전체 목록에서 모두 지원한다.
//! - 잘못된 thinking 접미 경고 문구(접미는 무시하고 `None`으로 돌려준다).
//! - `authHeader`, `webSearch`, `requestTransform`, `cacheRetention`, `streamIdleTimeoutMs`, `transport` 등
//!   `gjc_core::Model`에 대응 필드가 없는 설정(검증만 하고 모델에는 싣지 않는다).
//! - 시크릿 로테이션, 프로젝트 `.env` 신뢰 스냅샷, 홈 셸 rc 환경 소스.
//!
//! 주의: `gjc_core::Model.headers`에는 **해석이 끝난 헤더 값**이 들어가므로 `Model`을 `Debug`로 찍으면 값이
//! 보인다. 이 모듈의 타입(`Secret`, `CredentialEnv`, `ModelRegistry`)은 시크릿을 `Debug`에 싣지 않는다.

use crate::catalog::{self, ListedModel};
use crate::configured_discovery::{self, ConfiguredInput, ConfiguredSpec, InputEnv, ProviderOverride, StaticSpec};
use crate::paths::Paths;
use crate::sqlite_ro::{self, StoredCredential};
use gjc_core::{Api, CacheRetention, Effort, Model, ModelCost, RequestTransform, ThinkingConfig};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const DEFAULT_MAX_TOKENS: u64 = 16_384;
const COMMAND_TIMEOUT: Duration = Duration::from_millis(10_000);
const MAX_SCHEMA_ISSUES: usize = 50;
const THINKING_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

const KNOWN_APIS: [&str; 13] = [
    "openai-completions",
    "openai-responses",
    "openai-codex-responses",
    "azure-openai-responses",
    "anthropic-messages",
    "bedrock-converse-stream",
    "google-generative-ai",
    "google-vertex",
    "ollama-chat",
    "cursor-agent",
    "devin-acp",
    "antigravity-acp",
    "kiro-codewhisperer-stream",
];
const PROVIDER_KEYS: [&str; 19] = [
    "baseUrl",
    "apiKey",
    "apiKeyEnv",
    "credential",
    "api",
    "headers",
    "compat",
    "webSearch",
    "authHeader",
    "auth",
    "discovery",
    "requestTransform",
    "models",
    "modelOverrides",
    "disableStrictTools",
    "transport",
    "cacheRetention",
    "streamIdleTimeoutMs",
    "openaiCompat",
];
const MODEL_KEYS: [&str; 19] = [
    "id",
    "name",
    "api",
    "baseUrl",
    "reasoning",
    "thinking",
    "input",
    "output",
    "cost",
    "premiumMultiplier",
    "contextWindow",
    "maxTokens",
    "headers",
    "compat",
    "contextPromotionTarget",
    "wireModelId",
    "requestTransform",
    "cacheRetention",
    "streamIdleTimeoutMs",
];
/// 원본 `ModelOverrideSchema`의 키(모델 정의에서 `id`·`api`·`baseUrl`을 뺀 것).
const OVERRIDE_KEYS: [&str; 16] = [
    "name",
    "reasoning",
    "thinking",
    "input",
    "output",
    "cost",
    "premiumMultiplier",
    "contextWindow",
    "maxTokens",
    "headers",
    "compat",
    "contextPromotionTarget",
    "wireModelId",
    "requestTransform",
    "cacheRetention",
    "streamIdleTimeoutMs",
];
const TOP_KEYS: [&str; 4] = ["providers", "modelBindings", "equivalence", "profiles"];

/// `Debug`에 값이 드러나지 않는 비밀 문자열.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    /// 실제 값. 로그·오류 문자열에 넣지 말 것.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// 자격증명 환경 변수 조회기: 프로세스 환경(선택) → 오버레이 → 에이전트 `.env` → 설정 루트 `.env` → 홈 `.env`.
/// 프로젝트(cwd) `.env`는 읽지 않는다.
#[derive(Clone, Default)]
pub struct CredentialEnv {
    overlay: HashMap<String, String>,
    use_process: bool,
    files: Vec<HashMap<String, String>>,
}

impl std::fmt::Debug for CredentialEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialEnv")
            .field("overlay_keys", &self.overlay.len())
            .field("use_process", &self.use_process)
            .field("dotenv_files", &self.files.len())
            .finish()
    }
}

fn parse_dotenv(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        let v = v.trim();
        let v = match (v.chars().next(), v.chars().last()) {
            (Some(a @ ('"' | '\'')), Some(b)) if a == b && v.len() >= 2 => v.get(1..v.len() - 1).unwrap_or(""),
            _ => v,
        };
        out.insert(k.to_string(), v.to_string());
    }
    out
}

impl CredentialEnv {
    /// 프로세스 환경 + 에이전트/설정 루트/홈 `.env`.
    pub fn from_paths(paths: &Paths) -> Self {
        let files = [paths.agent_env_file(), paths.config_root_env_file(), paths.home_env_file()]
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .map(|t| parse_dotenv(&t))
            .collect();
        Self { overlay: HashMap::new(), use_process: true, files }
    }
    /// 주어진 맵만 쓴다(프로세스 환경을 보지 않는다).
    pub fn from_map(map: HashMap<String, String>) -> Self {
        Self { overlay: map, use_process: false, files: Vec::new() }
    }
    /// 값이 비어 있지 않을 때만 돌려준다.
    pub fn get(&self, name: &str) -> Option<String> {
        if self.use_process
            && let Some(v) = gjc_core::startup_env::credential_var(name) {
                return Some(v);
            }
        if let Some(v) = self.overlay.get(name).filter(|v| !v.is_empty()) {
            return Some(v.clone());
        }
        self.files.iter().find_map(|f| f.get(name).filter(|v| !v.is_empty()).cloned())
    }
}

fn command_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `sh -c`로 명령을 실행해 trim한 stdout을 돌려준다. 실패·타임아웃·빈 출력이면 `None`. 성공 결과만 캐시한다.
fn run_config_command(cmd: &str) -> Option<String> {
    if let Some(hit) = command_cache().lock().unwrap_or_else(|e| e.into_inner()).get(cmd) {
        return Some(hit.clone());
    }
    let mut child = Command::new("sh").arg("-c").arg(cmd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                break None;
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    if !status.is_some_and(|s| s.success()) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
    if text.is_empty() {
        return None;
    }
    command_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(cmd.to_string(), text.clone());
    Some(text)
}

/// `resolveConfigValue`: `!`로 시작하면 셸 명령, 아니면 환경변수(있으면) 아니면 문자열 자체.
pub fn resolve_config_value(config: &str, env: &CredentialEnv) -> Option<String> {
    if let Some(cmd) = config.strip_prefix('!') {
        return run_config_command(cmd);
    }
    Some(env.get(config).unwrap_or_else(|| config.to_string()))
}

/// 프로바이더별 API 키 환경변수(우선순위 순). 원본 `serviceProviderMap`의 환경변수 기반 항목.
pub fn provider_env_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "alibaba-token-plan" => &["ALIBABA_TOKEN_PLAN_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "google" => &["GEMINI_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "cerebras" => &["CEREBRAS_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        // 번들 확장 `grok-build`: `apiKey: 'GROK_CLI_OAUTH_TOKEN'`(환경변수가 있을 때만 등록, `register.ts:35`).
        "grok-build" => &["GROK_CLI_OAUTH_TOKEN"],
        "fireworks" => &["FIREWORKS_API_KEY"],
        "firepass" => &["FIREPASS_API_KEY"],
        "fugu" => &["FUGU_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "kilo" => &["KILO_API_KEY"],
        "vercel-ai-gateway" => &["AI_GATEWAY_API_KEY"],
        "zai" => &["ZAI_API_KEY"],
        "glm-zcode" => &["GLM_ZCODE_API_KEY"],
        "jetbrains-junie" => &["JUNIE_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "minimax" => &["MINIMAX_API_KEY"],
        "minimax-code" => &["MINIMAX_CODE_API_KEY"],
        "commandcode-goat" => &["CMD_API_KEY"],
        "minimax-code-cn" => &["MINIMAX_CODE_CN_API_KEY"],
        "opencode-go" | "opencode-zen" => &["OPENCODE_API_KEY"],
        "cursor" => &["CURSOR_ACCESS_TOKEN"],
        "deepseek" => &["DEEPSEEK_API_KEY"],
        "deepinfra" => &["DEEPINFRA_API_KEY"],
        "openai-codex" => &["OPENAI_CODEX_OAUTH_TOKEN"],
        "azure-openai" | "azure-openai-responses" => &["AZURE_OPENAI_API_KEY"],
        "exa" => &["EXA_API_KEY"],
        "jina" => &["JINA_API_KEY"],
        "brave" => &["BRAVE_API_KEY"],
        "perplexity" => &["PERPLEXITY_API_KEY"],
        "tavily" => &["TAVILY_API_KEY"],
        "parallel" => &["PARALLEL_API_KEY"],
        "kagi" => &["KAGI_API_KEY"],
        "keenable" => &["KEENABLE_API_KEY"],
        "kiro" => &["KIRO_API_KEY", "AWS_BEARER_TOKEN_KIRO"],
        "github-copilot" => &["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"],
        "anthropic" => &["ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"],
        "gitlab-duo" => &["GITLAB_TOKEN"],
        "google-vertex" => &["GOOGLE_CLOUD_API_KEY"],
        "amazon-bedrock" => &["AWS_BEARER_TOKEN_BEDROCK"],
        "synthetic" => &["SYNTHETIC_API_KEY"],
        "cloudflare-ai-gateway" => &["CLOUDFLARE_AI_GATEWAY_API_KEY"],
        "huggingface" => &["HUGGINGFACE_HUB_TOKEN", "HF_TOKEN"],
        "litellm" => &["LITELLM_API_KEY"],
        "moonshot" => &["MOONSHOT_API_KEY"],
        "nvidia" => &["NVIDIA_API_KEY"],
        "nanogpt" => &["NANO_GPT_API_KEY"],
        "lm-studio" => &["LM_STUDIO_API_KEY"],
        "omlx" => &["OMLX_API_KEY"],
        "rapid-mlx" => &["RAPID_MLX_API_KEY"],
        "ollama" => &["OLLAMA_API_KEY"],
        "ollama-cloud" => &["OLLAMA_CLOUD_API_KEY"],
        "llama.cpp" => &["LLAMA_CPP_API_KEY"],
        "qianfan" => &["QIANFAN_API_KEY"],
        "qwen-portal" => &["QWEN_OAUTH_TOKEN", "QWEN_PORTAL_API_KEY"],
        "together" => &["TOGETHER_API_KEY"],
        "zenmux" => &["ZENMUX_API_KEY"],
        "opengateway" => &["OPENGATEWAY_API_KEY"],
        "bizrouter" => &["BIZROUTER_API_KEY"],
        "mara" => &["MARA_API_KEY"],
        "venice" => &["VENICE_API_KEY"],
        "vllm" => &["VLLM_API_KEY"],
        "sglang" => &["SGLANG_API_KEY"],
        "xiaomi" => &["XIAOMI_API_KEY"],
        _ => &[],
    }
}

/// 원본 `getProviderBaseUrlEnvKeys`(`model-registry.ts:1157`): 공급자별 별칭 + 일반 `<NAME>_BASE_URL`
/// (공급자 id의 영숫자 아닌 덩어리를 `_`로, 대문자).
fn provider_base_url_env_keys(provider: &str) -> Vec<String> {
    let mut keys: Vec<String> = match provider {
        "anthropic" => vec!["ANTHROPIC_BASE_URL".into()],
        "google" => vec!["GOOGLE_BASE_URL".into(), "GEMINI_BASE_URL".into()],
        "google-vertex" => vec!["GOOGLE_VERTEX_BASE_URL".into(), "GOOGLE_BASE_URL".into(), "GEMINI_BASE_URL".into()],
        "openai" => vec!["OPENAI_BASE_URL".into()],
        _ => Vec::new(),
    };
    let normalized: String = {
        let mut s = String::new();
        let mut sep = false;
        for c in provider.chars() {
            if c.is_ascii_alphanumeric() {
                if sep && !s.is_empty() {
                    s.push('_');
                }
                sep = false;
                s.push(c.to_ascii_uppercase());
            } else {
                sep = true;
            }
        }
        s
    };
    if !normalized.is_empty() && !keys.contains(&format!("{normalized}_BASE_URL")) {
        keys.push(format!("{normalized}_BASE_URL"));
    }
    keys
}

/// 번들 확장 `grok-build`가 등록하는 모델(원본 `register.ts` `registerProvider('grok-build', …)`의 `models`).
/// 기본 주소는 `getBaseUrl()`(안전하지 않은 재정의는 무시). 비추론 모델은 `thinking` 없음, 추론 모델은 `low`~(상한|`xhigh`) 단계.
pub fn grok_build_models(env: &CredentialEnv) -> Vec<catalog::ListedModel> {
    use gjc_ai::grok_build as gb;
    const ORDER: [&str; 6] = THINKING_ORDER;
    let base_url = gb::base_url(&|n| env.get(n));
    gb::resolve_models()
        .into_iter()
        .map(|m| {
            let max = gb::max_reasoning_effort(&m.id).unwrap_or(Effort::Xhigh);
            let thinking = m.reasoning.then(|| {
                let (lo, hi) = (1, ORDER.iter().position(|x| *x == max.as_str()).unwrap_or(4));
                ThinkingConfig { mode: Some("effort".into()), levels: ORDER[lo..=hi].iter().map(|s| s.to_string()).collect(), default_level: None }
            });
            let compat = if m.reasoning && gb::supports_reasoning_effort(&m.id) { serde_json::json!({"supportsReasoningEffort": true}) } else { Value::Null };
            let model = Model {
                id: m.id.clone(),
                name: m.name.clone(),
                api: Api::GrokCliResponses,
                provider: gb::PROVIDER.to_string(),
                base_url: base_url.trim_end_matches('/').to_string(),
                reasoning: m.reasoning,
                input: m.input.iter().map(|s| s.to_string()).collect(),
                cost: m.cost,
                context_window: m.context_window,
                max_tokens: m.max_tokens,
                max_tokens_configured: true,
                headers: BTreeMap::new(),
                compat,
                thinking,
                wire_model_id: None,
                is_oauth: false,
                long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
                apply_patch_tool_type: None,
            };
            catalog::ListedModel::from_model(&model)
        })
        .collect()
}

/// 지원하지 않는 API라서 모델 목록에서 빠진 항목.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedModel {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub api: String,
}

/// 프로바이더의 인증 설정.
#[derive(Debug, Clone, Default)]
struct ProviderAuth {
    api_key: Option<Secret>,
    api_key_env: Option<String>,
    /// `auth: none` — 자격 없이 쓰는 공급자(원본 `keylessProviders`, `model-registry.ts:4193`).
    auth_none: bool,
    /// `authHeader` — true일 때 요청별 사본의 Authorization 헤더에 Bearer 토큰을 싣는다(#8135).
    auth_header: Option<bool>,
    /// `credential: store` — 저장 자격(agent.db) 사용 선언.
    credential_store: bool,
}

/// `models.yml` 파싱 결과.
#[derive(Debug, Clone, Default)]
pub struct ParsedModels {
    pub models: Vec<Model>,
    pub unsupported: Vec<UnsupportedModel>,
    /// `modelBindings` 원본(없으면 `None`).
    pub model_bindings: Option<Value>,
    /// `profiles` 원본(없으면 `None`). 호스트 `models.profiles.list`가 읽는다.
    pub profiles: Option<Value>,
    /// `equivalence` 원본(없으면 `None`). 정식(canonical) 모델 표의 `overrides`·`exclude`다.
    pub equivalence: Option<Value>,
    providers: BTreeMap<String, ProviderAuth>,
    /// 공급자별 디스커버리 원본 설정(`configured_discovery`).
    configured: BTreeMap<String, ConfiguredSpec>,
    /// 공급자별 번들 모델 재정의(원본 `#providerOverrides`, `model-registry.ts:4159`). `models` 유무와 무관하게 등록된다.
    provider_overrides: BTreeMap<String, ProviderOverride>,
    /// 정적 모델의 원형과 직접 적은 필드(디스커버리 결과와 합칠 때 정적이 이기는 필드를 가린다).
    static_specs: HashMap<(String, String), (Model, StaticSpec, Option<Value>)>,
}

/// 스키마 위반(경로, 문구)과 `providers` 레코드의 이름 차례. 검사 순서와 상관없이 zod가 내는 차례([`issue_order`])로
/// 정렬해 보인다.
struct Issues(Vec<(String, String)>, Vec<String>);

/// zod 객체는 모양(shape)의 키 차례로 자식 위반을 내고, 모르는 키(`Unrecognized key`)는 그 객체의 끝에 낸다(zod 4.4.3 실측).
/// 레코드(`providers`)는 이름이 나온 차례, 배열(`models`)은 원소 차례다. 그 밖의 깊이는 검사한 차례를 지킨다(안정 정렬).
fn issue_order(path: &str, msg: &str, providers: &[String]) -> Vec<usize> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut key = Vec::with_capacity(segs.len() + 1);
    let mut level: Option<&[&str]> = Some(&TOP_KEYS);
    let mut i = 0;
    while i < segs.len() {
        let seg = segs[i];
        // 모양을 모르는 깊이(레코드·중첩 객체)는 깊이와 상관없이 검사한 차례를 지킨다. 그 안의 모르는 키 위반도 검사하는 쪽이
        // zod 차례(객체 끝)로 낸다.
        let Some(keys) = level else {
            key.push(0);
            return key;
        };
        key.push(keys.iter().position(|x| *x == seg).unwrap_or(keys.len()));
        level = None;
        // `modelBindings`·`equivalence`·`profiles`는 `models_schema`가 이미 zod 차례로 낸다(안정 정렬이 그대로 둔다).
        if keys == TOP_KEYS && seg != "providers" {
            return key;
        }
        if keys == TOP_KEYS && seg == "providers" {
            if let Some(name) = segs.get(i + 1) {
                key.push(providers.iter().position(|p| p == name).unwrap_or(providers.len()));
                i += 1;
                level = Some(&PROVIDER_KEYS);
            }
        } else if keys == PROVIDER_KEYS && seg == "models"
            && let Some(idx) = segs.get(i + 1)
        {
            key.push(idx.parse().unwrap_or(0));
            i += 1;
            level = Some(&MODEL_KEYS);
        }
        i += 1;
    }
    if msg.starts_with("Unrecognized key") {
        key.push(usize::MAX);
    }
    key
}

impl Issues {
    fn add(&mut self, path: &str, msg: impl AsRef<str>) {
        self.0.push((path.to_string(), msg.as_ref().to_string()));
    }
    fn into_error(mut self) -> String {
        let providers = std::mem::take(&mut self.1);
        self.0.sort_by_cached_key(|(p, m)| issue_order(p, m, &providers));
        let lines: Vec<String> = self
            .0
            .iter()
            .take(MAX_SCHEMA_ISSUES)
            .map(|(p, m)| format!("{}: {m}", if p.is_empty() { "root" } else { p }))
            .collect();
        match lines.as_slice() {
            [one] => format!("Failed to load config file models, Schema error: {one}"),
            many => {
                let mut s = String::from("Failed to load config file models, Schema error:");
                for m in many {
                    s.push_str("\n  - ");
                    s.push_str(m);
                }
                s
            }
        }
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// zod strict 객체는 모르는 키를 위반 하나로 낸다(둘 이상이면 `Unrecognized keys: "a", "b"`, 4.4.3 실측).
fn check_unknown_keys(obj: &Map<String, Value>, allowed: &[&str], path: &str, issues: &mut Issues) {
    let unknown: Vec<String> = obj.keys().filter(|k| !allowed.contains(&k.as_str())).map(|k| format!("\"{k}\"")).collect();
    match unknown.len() {
        0 => {}
        1 => issues.add(path, format!("Unrecognized key: {}", unknown[0])),
        _ => issues.add(path, format!("Unrecognized keys: {}", unknown.join(", "))),
    }
}

/// 비어 있지 않은 문자열 필드.
fn opt_nonempty_str<'a>(obj: &'a Map<String, Value>, key: &str, path: &str, issues: &mut Issues) -> Option<&'a str> {
    match obj.get(key) {
        None => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        Some(Value::String(_)) => {
            issues.add(&format!("{path}/{key}"), "Too small: expected string to have >=1 characters");
            None
        }
        Some(other) => {
            issues.add(&format!("{path}/{key}"), format!("Invalid input: expected string, received {}", type_name(other)));
            None
        }
    }
}

fn opt_bool(obj: &Map<String, Value>, key: &str, path: &str, issues: &mut Issues) -> Option<bool> {
    match obj.get(key) {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(other) => {
            issues.add(&format!("{path}/{key}"), format!("Invalid input: expected boolean, received {}", type_name(other)));
            None
        }
    }
}

fn opt_object<'a>(obj: &'a Map<String, Value>, key: &str, path: &str, issues: &mut Issues) -> Option<&'a Map<String, Value>> {
    match obj.get(key) {
        None => None,
        Some(Value::Object(o)) => Some(o),
        Some(other) => {
            issues.add(&format!("{path}/{key}"), format!("Invalid input: expected object, received {}", type_name(other)));
            None
        }
    }
}

fn opt_headers(obj: &Map<String, Value>, key: &str, path: &str, issues: &mut Issues) -> Option<Vec<(String, String)>> {
    let o = opt_object(obj, key, path, issues)?;
    let mut out = Vec::with_capacity(o.len());
    for (k, v) in o {
        match v {
            Value::String(s) => out.push((k.clone(), s.clone())),
            other => issues.add(&format!("{path}/{key}/{k}"), format!("Invalid input: expected string, received {}", type_name(other))),
        }
    }
    Some(out)
}

fn check_api(value: Option<&str>, path: &str, issues: &mut Issues) {
    if let Some(a) = value
        && !KNOWN_APIS.contains(&a) {
            let opts = KNOWN_APIS.iter().map(|x| format!("\"{x}\"")).collect::<Vec<_>>().join("|");
            issues.add(&format!("{path}/api"), format!("Invalid option: expected one of {opts}"));
        }
}

fn resolve_headers(parts: &[&[(String, String)]], env: &CredentialEnv) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for part in parts {
        for (k, v) in *part {
            match resolve_config_value(v, env).filter(|r| !r.is_empty()) {
                Some(r) => {
                    out.insert(k.clone(), r);
                }
                None => {
                    out.remove(k);
                }
            }
        }
    }
    out
}

fn merge_compat(layers: &[Option<&Map<String, Value>>]) -> Value {
    let mut out = Map::new();
    for l in layers.iter().flatten() {
        for (k, v) in *l {
            out.insert(k.clone(), v.clone());
        }
    }
    if out.is_empty() { Value::Null } else { Value::Object(out) }
}

/// 원본 `normalizeLocalOpenAICompatBaseUrl`(`model-registry.ts:1187`): 경로 끝에 `/v1`을 보장하고 쿼리·해시를 뗀다.
fn normalize_openai_compat_base_url(base_url: &str) -> String {
    match reqwest::Url::parse(base_url) {
        Ok(u) => {
            let trimmed = u.path().trim_end_matches('/');
            let path = if trimmed.ends_with("/v1") {
                if trimmed.is_empty() { "/v1".to_string() } else { trimmed.to_string() }
            } else {
                format!("{trimmed}/v1")
            };
            format!("{}{path}", u.origin().ascii_serialization())
        }
        Err(_) => {
            let trimmed = base_url.trim_end_matches('/');
            if trimmed.ends_with("/v1") { trimmed.to_string() } else { format!("{trimmed}/v1") }
        }
    }
}

fn parse_thinking(model_obj: &Map<String, Value>, path: &str, issues: &mut Issues) -> Option<ThinkingConfig> {
    let t = opt_object(model_obj, "thinking", path, issues)?;
    let tp = format!("{path}/thinking");
    const EFFORT_OPTIONS: &str = "Invalid option: expected one of \"minimal\"|\"low\"|\"medium\"|\"high\"|\"xhigh\"|\"max\"";
    // 원본 `ModelThinkingSchema`: `minLevel`·`maxLevel`·`mode`는 필수다(빠지면 값이 틀린 것과 같은 문구). 위반은 모양 차례로 낸다.
    let level_of = |key: &str, required: bool, issues: &mut Issues| -> Option<String> {
        match t.get(key) {
            None if !required => None,
            Some(Value::String(s)) if THINKING_ORDER.contains(&s.as_str()) => Some(s.clone()),
            _ => {
                issues.add(&format!("{tp}/{key}"), EFFORT_OPTIONS);
                None
            }
        }
    };
    let min = level_of("minLevel", true, issues);
    let max = level_of("maxLevel", true, issues);
    let mode = match t.get("mode") {
        Some(Value::String(s))
            if ["effort", "budget", "google-level", "anthropic-adaptive", "anthropic-budget-effort"].contains(&s.as_str()) =>
        {
            Some(s.clone())
        }
        _ => {
            issues.add(&format!("{tp}/mode"), "Invalid option: expected one of \"effort\"|\"budget\"|\"google-level\"|\"anthropic-adaptive\"|\"anthropic-budget-effort\"");
            None
        }
    };
    let default_level = level_of("defaultLevel", false, issues);
    match t.get("levels") {
        None | Some(Value::Array(_)) => {}
        Some(other) => issues.add(&format!("{tp}/levels"), format!("Invalid input: expected array, received {}", type_name(other))),
    }
    if let Some(Value::Array(a)) = t.get("levels") {
        for (i, x) in a.iter().enumerate() {
            if !x.as_str().is_some_and(|s| THINKING_ORDER.contains(&s)) {
                issues.add(&format!("{tp}/levels/{i}"), EFFORT_OPTIONS);
            }
        }
    }
    let levels: Vec<String> = match t.get("levels") {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => {
            let lo = min.as_deref().and_then(|m| THINKING_ORDER.iter().position(|x| *x == m)).unwrap_or(0);
            let hi = max.as_deref().and_then(|m| THINKING_ORDER.iter().position(|x| *x == m)).unwrap_or(THINKING_ORDER.len() - 1);
            if t.contains_key("minLevel") || t.contains_key("maxLevel") {
                THINKING_ORDER.iter().enumerate().filter(|(i, _)| *i >= lo && *i <= hi).map(|(_, s)| (*s).to_string()).collect()
            } else {
                Vec::new()
            }
        }
    };
    Some(ThinkingConfig { mode, levels, default_level })
}

/// `positive_int`이면 `maxTokens` 규칙([`check_max_tokens`]), 아니면 `z.number()`(음수·0은 의미 검사가 거절한다).
fn num_u64(obj: &Map<String, Value>, key: &str, path: &str, positive_int: bool, issues: &mut Issues) -> Option<u64> {
    match obj.get(key) {
        None => None,
        Some(Value::Number(n)) if positive_int => {
            check_max_tokens(obj, path, issues);
            n.as_u64().filter(|u| *u > 0)
        }
        Some(Value::Number(n)) => Some(n.as_f64().unwrap_or(0.0).max(0.0) as u64),
        Some(other) => {
            issues.add(&format!("{path}/{key}"), format!("Invalid input: expected number, received {}", type_name(other)));
            None
        }
    }
}

/// 원본 `CacheRetentionSchema`(`z.enum(["none", "short", "long"])`).
fn opt_cache_retention(obj: &Map<String, Value>, path: &str, issues: &mut Issues) -> Option<CacheRetention> {
    let v = obj.get("cacheRetention")?;
    let parsed = v.as_str().and_then(CacheRetention::parse);
    if parsed.is_none() {
        issues.add(&format!("{path}/cacheRetention"), "Invalid option: expected one of \"none\"|\"short\"|\"long\"");
    }
    parsed
}

/// 원본 `StreamIdleTimeoutMsSchema`(`z.number().int().finite().nonnegative().max(2 ** 31 - 1)`). 정수가 아니면 그 위반만 적는다
/// (zod `int`는 실패하면 뒤 검사를 멈춘다, 4.4.3 실측).
fn opt_stream_idle_ms(obj: &Map<String, Value>, path: &str, issues: &mut Issues) -> Option<u64> {
    const MAX: f64 = 2_147_483_647.0;
    let v = obj.get("streamIdleTimeoutMs")?;
    let at = format!("{path}/streamIdleTimeoutMs");
    let Some(f) = v.as_f64() else {
        issues.add(&at, format!("Invalid input: expected number, received {}", type_name(v)));
        return None;
    };
    if f.fract() != 0.0 {
        issues.add(&at, "Invalid input: expected int, received number");
        return None;
    }
    let mut ok = true;
    if f < 0.0 {
        issues.add(&at, "Too small: expected number to be >=0");
        ok = false;
    }
    if f > MAX {
        issues.add(&at, "Too big: expected number to be <=2147483647");
        ok = false;
    }
    ok.then_some(f as u64)
}

fn parse_cost(model_obj: &Map<String, Value>, path: &str, issues: &mut Issues) -> ModelCost {
    let Some(c) = opt_object(model_obj, "cost", path, issues) else { return ModelCost::default() };
    let cp = format!("{path}/cost");
    let mut get = |k: &str| -> f64 {
        match c.get(k) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(other) => {
                issues.add(&format!("{cp}/{k}"), format!("Invalid input: expected number, received {}", type_name(other)));
                0.0
            }
            None => {
                issues.add(&format!("{cp}/{k}"), "Invalid input: expected number, received undefined");
                0.0
            }
        }
    };
    ModelCost { input: get("input"), output: get("output"), cache_read: get("cacheRead"), cache_write: get("cacheWrite") }
}

fn parse_input_list(model_obj: &Map<String, Value>, path: &str, issues: &mut Issues) -> Vec<String> {
    parse_modalities(model_obj, "input", path, issues).unwrap_or_else(|| vec!["text".to_string()])
}

/// `z.array(z.enum(["text", "image"]))`(`input`·`output`). 없거나 배열이 아니면 `None`.
fn parse_modalities(obj: &Map<String, Value>, key: &str, path: &str, issues: &mut Issues) -> Option<Vec<String>> {
    match obj.get(key) {
        None => None,
        Some(Value::Array(a)) => {
            let mut out = Vec::new();
            for (i, x) in a.iter().enumerate() {
                match x.as_str() {
                    Some(s @ ("text" | "image")) => out.push(s.to_string()),
                    _ => issues.add(&format!("{path}/{key}/{i}"), "Invalid option: expected one of \"text\"|\"image\""),
                }
            }
            Some(out)
        }
        Some(other) => {
            issues.add(&format!("{path}/{key}"), format!("Invalid input: expected array, received {}", type_name(other)));
            None
        }
    }
}

/// `z.number()`.
fn opt_number(obj: &Map<String, Value>, key: &str, path: &str, issues: &mut Issues) -> Option<f64> {
    match obj.get(key) {
        None => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(other) => {
            issues.add(&format!("{path}/{key}"), format!("Invalid input: expected number, received {}", type_name(other)));
            None
        }
    }
}

/// `maxTokens`: `z.number().int().finite().positive().max(Number.MAX_SAFE_INTEGER)`. 정수가 아니면 그 위반만 낸다.
fn check_max_tokens(obj: &Map<String, Value>, path: &str, issues: &mut Issues) {
    let Some(f) = opt_number(obj, "maxTokens", path, issues) else { return };
    let at = format!("{path}/maxTokens");
    if f.fract() != 0.0 {
        issues.add(&at, "Invalid input: expected int, received number");
        return;
    }
    if f <= 0.0 {
        issues.add(&at, "Too small: expected number to be >0");
    }
    if f > 9_007_199_254_740_991.0 {
        issues.add(&at, "Too big: expected number to be <=9007199254740991");
    }
}

/// 원본 `RequestTransformSchema`(strict). 위반은 모양 차례, 모르는 키는 끝에 낸다.
fn opt_request_transform(obj: &Map<String, Value>, path: &str, issues: &mut Issues) -> Option<RequestTransform> {
    let v = obj.get("requestTransform")?;
    let at = format!("{path}/requestTransform");
    let Value::Object(t) = v else {
        issues.add(&at, format!("Invalid input: expected object, received {}", type_name(v)));
        return None;
    };
    if t.get("profile").is_some_and(|p| p.as_str() != Some("openai-proxy")) {
        issues.add(&format!("{at}/profile"), "Invalid input: expected \"openai-proxy\"");
    }
    match t.get("stripHeaders") {
        None => {}
        Some(Value::Array(a)) => {
            for (i, x) in a.iter().enumerate() {
                match x {
                    Value::String(s) if !s.is_empty() => {}
                    Value::String(_) => issues.add(&format!("{at}/stripHeaders/{i}"), "Too small: expected string to have >=1 characters"),
                    other => issues.add(&format!("{at}/stripHeaders/{i}"), format!("Invalid input: expected string, received {}", type_name(other))),
                }
            }
        }
        Some(other) => issues.add(&format!("{at}/stripHeaders"), format!("Invalid input: expected array, received {}", type_name(other))),
    }
    match t.get("setHeaders") {
        None => {}
        Some(Value::Object(h)) => {
            for (k, x) in h {
                if !(x.is_string() || x.is_null()) {
                    issues.add(&format!("{at}/setHeaders/{k}"), format!("Invalid input: expected string, received {}", type_name(x)));
                }
            }
        }
        Some(other) => issues.add(&format!("{at}/setHeaders"), format!("Invalid input: expected record, received {}", type_name(other))),
    }
    if let Some(e) = t.get("extraBody").filter(|e| !e.is_object()) {
        issues.add(&format!("{at}/extraBody"), format!("Invalid input: expected record, received {}", type_name(e)));
    }
    check_unknown_keys(t, &["profile", "stripHeaders", "setHeaders", "extraBody"], &at, issues);
    RequestTransform::from_json(v)
}

/// 원본 `ModelOverrideSchema`(strict) 검사. `modelOverrides` 아래는 [`issue_order`]가 검사 차례를 지키므로 모양 차례로
/// 검사하고 모르는 키는 각 객체의 끝에 낸다.
fn check_model_overrides(p: &Map<String, Value>, path: &str, issues: &mut Issues) {
    let Some(v) = p.get("modelOverrides") else { return };
    let at = format!("{path}/modelOverrides");
    let Value::Object(overrides) = v else {
        issues.add(&at, format!("Invalid input: expected record, received {}", type_name(v)));
        return;
    };
    for (id, ov) in overrides {
        let op = format!("{at}/{id}");
        let Value::Object(o) = ov else {
            issues.add(&op, format!("Invalid input: expected object, received {}", type_name(ov)));
            continue;
        };
        opt_nonempty_str(o, "name", &op, issues);
        opt_bool(o, "reasoning", &op, issues);
        parse_thinking(o, &op, issues);
        parse_modalities(o, "input", &op, issues);
        parse_modalities(o, "output", &op, issues);
        if let Some(c) = opt_object(o, "cost", &op, issues) {
            for k in ["input", "output", "cacheRead", "cacheWrite"] {
                opt_number(c, k, &format!("{op}/cost"), issues);
            }
        }
        opt_number(o, "premiumMultiplier", &op, issues);
        opt_number(o, "contextWindow", &op, issues);
        check_max_tokens(o, &op, issues);
        opt_headers(o, "headers", &op, issues);
        opt_object(o, "compat", &op, issues);
        opt_nonempty_str(o, "contextPromotionTarget", &op, issues);
        opt_nonempty_str(o, "wireModelId", &op, issues);
        opt_request_transform(o, &op, issues);
        opt_cache_retention(o, &op, issues);
        opt_stream_idle_ms(o, &op, issues);
        check_unknown_keys(o, &OVERRIDE_KEYS, &op, issues);
    }
}

/// `models.yml` 본문을 파싱·검증한다. 오류 문구는 원본 형식을 따른다.
pub fn parse_models_yml(text: &str, env: &CredentialEnv) -> Result<ParsedModels, String> {
    // 원본 `ConfigError(…, { stage: "Unexpected" })`. 파서 문구는 원본(Bun YAML)과 다르다.
    let root: Value = serde_yaml_ng::from_str(text).map_err(|e| format!("Failed to load config file models, Unexpected error: {e}"))?;
    let root = match root {
        Value::Null => Value::Object(Map::new()),
        other => other,
    };
    let mut issues = Issues(Vec::new(), Vec::new());
    let Value::Object(top) = &root else {
        issues.add("", format!("Invalid input: expected object, received {}", type_name(&root)));
        return Err(issues.into_error());
    };
    check_unknown_keys(top, &TOP_KEYS, "", &mut issues);
    let mut out = ParsedModels { model_bindings: top.get("modelBindings").cloned(), profiles: top.get("profiles").cloned(), equivalence: top.get("equivalence").cloned(), ..Default::default() };
    let mut semantic: Option<String> = None;
    match top.get("providers") {
        None => {}
        Some(Value::Object(providers)) => {
            issues.1 = providers.keys().cloned().collect();
            for (name, pv) in providers {
                if let Err(e) = parse_provider(name, pv, env, &mut issues, &mut out) {
                    semantic.get_or_insert(e);
                }
            }
        }
        Some(other) => issues.add("/providers", format!("Invalid input: expected object, received {}", type_name(other))),
    }
    issues.0.extend(crate::models_schema::section_issues(top));
    if !issues.0.is_empty() {
        return Err(issues.into_error());
    }
    // 원본 `validateModelsConfig`가 던진 일반 오류는 `Validate(models)` 단계 ConfigError로 감싼다.
    match semantic {
        Some(e) => Err(format!("Failed to load config file models, Validate(models) error: {e}")),
        None => Ok(out),
    }
}

/// 프로바이더 한 건. 스키마 위반은 `issues`에, 의미 검증 오류는 `Err`로 돌려준다.
fn parse_provider(name: &str, pv: &Value, env: &CredentialEnv, issues: &mut Issues, out: &mut ParsedModels) -> Result<(), String> {
    let path = format!("/providers/{name}");
    let Value::Object(p) = pv else {
        issues.add(&path, format!("Invalid input: expected object, received {}", type_name(pv)));
        return Ok(());
    };
    check_unknown_keys(p, &PROVIDER_KEYS, &path, issues);
    let mut base_url = opt_nonempty_str(p, "baseUrl", &path, issues).map(str::to_string);
    let provider_base_url = base_url.clone();
    let mut api_key = opt_nonempty_str(p, "apiKey", &path, issues).map(str::to_string);
    let raw_api_key = api_key.clone();
    let mut api_key_env = opt_nonempty_str(p, "apiKeyEnv", &path, issues).map(str::to_string);
    let raw_api_key_env = api_key_env.clone();
    let credential = match p.get("credential") {
        None => None,
        Some(Value::String(s)) if s == "store" => Some("store"),
        Some(_) => {
            issues.add(&format!("{path}/credential"), "Invalid input: expected \"store\"");
            None
        }
    };
    let api = opt_nonempty_str(p, "api", &path, issues).map(str::to_string);
    check_api(api.as_deref(), &path, issues);
    let provider_headers = opt_headers(p, "headers", &path, issues);
    let provider_compat = opt_object(p, "compat", &path, issues);
    let disable_strict = opt_bool(p, "disableStrictTools", &path, issues).unwrap_or(false);
    let auth = opt_nonempty_str(p, "auth", &path, issues).map(str::to_string);
    if let Some(a) = auth.as_deref()
        && !["apiKey", "none", "oauth"].contains(&a) {
            issues.add(&format!("{path}/auth"), "Invalid option: expected one of \"apiKey\"|\"none\"|\"oauth\"");
        }
    let streaming_idle = p.contains_key("streamIdleTimeoutMs");
    let pi_native = p.get("transport").and_then(Value::as_str) == Some("pi-native");
    if p.contains_key("transport") && !pi_native {
        issues.add(&format!("{path}/transport"), "Invalid input: expected \"pi-native\"");
    }
    let auth_header = opt_bool(p, "authHeader", &path, issues);
    let provider_retention = opt_cache_retention(p, &path, issues);
    let provider_idle = opt_stream_idle_ms(p, &path, issues);
    let provider_rt = opt_request_transform(p, &path, issues);
    check_model_overrides(p, &path, issues);

    // openaiCompat
    let mut compat_defaults: Option<Map<String, Value>> = None;
    let mut oc_base_url: Option<String> = None;
    let mut oc_api_key: Option<String> = None;
    let mut oc_api_key_env: Option<String> = None;
    let mut effective_api = api.clone();
    let mut has_openai_compat = false;
    if let Some(oc) = opt_object(p, "openaiCompat", &path, issues) {
        has_openai_compat = true;
        let ocp = format!("{path}/openaiCompat");
        check_unknown_keys(oc, &["baseUrl", "apiKey", "apiKeyEnv"], &ocp, issues);
        match opt_nonempty_str(oc, "baseUrl", &ocp, issues) {
            Some(b) => {
                oc_base_url = Some(b.to_string());
                base_url.get_or_insert_with(|| b.to_string());
            }
            None if !oc.contains_key("baseUrl") => issues.add(&format!("{ocp}/baseUrl"), "Invalid input: expected string, received undefined"),
            None => {}
        }
        if let Some(k) = opt_nonempty_str(oc, "apiKey", &ocp, issues) {
            oc_api_key = Some(k.to_string());
            api_key.get_or_insert_with(|| k.to_string());
        }
        if let Some(k) = opt_nonempty_str(oc, "apiKeyEnv", &ocp, issues) {
            oc_api_key_env = Some(k.to_string());
            api_key_env.get_or_insert_with(|| k.to_string());
        }
        effective_api.get_or_insert_with(|| "openai-completions".to_string());
        let mut m = Map::new();
        for k in ["supportsStore", "supportsDeveloperRole", "supportsReasoningEffort"] {
            m.insert(k.to_string(), Value::Bool(false));
        }
        compat_defaults = Some(m);
    }
    let strict_compat = disable_strict.then(|| {
        let mut m = Map::new();
        m.insert("disableStrictTools".to_string(), Value::Bool(true));
        m
    });

    // 원본 `#loadCustomModels`(`model-registry.ts:4159~4191`): `models` 유무와 무관하게, 전송을 바꾸는 키가 하나라도
    // 있으면 공급자 재정의를 등록한다. `openaiCompat` 갈래가 먼저 들어가고 일반 갈래가 `#mergeProviderOverride`로 합쳐진다.
    let mut provider_override = has_openai_compat.then(|| ProviderOverride {
        base_url: oc_base_url.as_deref().map(normalize_openai_compat_base_url),
        headers: Vec::new(),
        compat: compat_defaults.clone(),
        cache_retention: None,
        stream_idle_timeout_ms: None,
        request_transform: None,
    });
    if provider_base_url.is_some()
        || provider_headers.is_some()
        || api_key.is_some()
        || api_key_env.is_some()
        || p.contains_key("authHeader")
        || provider_compat.is_some()
        || disable_strict
        || p.contains_key("requestTransform")
        || p.contains_key("transport")
        || p.contains_key("cacheRetention")
        || streaming_idle
    {
        let next = ProviderOverride {
            base_url: provider_base_url.clone(),
            headers: provider_headers.clone().unwrap_or_default(),
            compat: match merge_compat(&[provider_compat, strict_compat.as_ref()]) {
                Value::Object(m) => Some(m),
                _ => None,
            },
            cache_retention: provider_retention,
            stream_idle_timeout_ms: provider_idle,
            request_transform: provider_rt.clone(),
        };
        provider_override = Some(match provider_override {
            Some(base) => base.merged(next),
            None => next,
        });
    }
    if let Some(ov) = provider_override {
        out.provider_overrides.insert(name.to_string(), ov);
    }

    let model_values: &[Value] = match p.get("models") {
        None => &[],
        Some(Value::Array(a)) => a.as_slice(),
        Some(other) => {
            issues.add(&format!("{path}/models"), format!("Invalid input: expected array, received {}", type_name(other)));
            &[]
        }
    };

    // 의미 검증(validateProviderConfiguration). 원본은 스키마 검사(zod)를 모두 마친 뒤에 하므로, 첫 의미 오류를 담아 두고
    // 아래 모델 항목의 스키마 검사까지 계속한다.
    let mut sem: Option<String> = None;
    let mut fail = |e: String| {
        sem.get_or_insert(e);
    };
    if credential == Some("store") {
        if raw_api_key.is_some() {
            fail(format!(
                "Provider {name}: \"credential: store\" cannot be combined with \"apiKey\"; \"credential: store\" already declares the credential."
            ));
        }
        if raw_api_key_env.is_some() {
            fail(format!(
                "Provider {name}: \"credential: store\" cannot be combined with \"apiKeyEnv\"; \"credential: store\" already declares the credential."
            ));
        }
        if auth.as_deref() == Some("oauth") {
            fail(format!(
                "Provider {name}: \"credential: store\" cannot be combined with \"auth: oauth\"; the store declaration already supplies an API key credential."
            ));
        }
        if auth.as_deref() == Some("none") {
            fail(format!(
                "Provider {name}: \"credential: store\" requires authentication and cannot be combined with \"auth: none\"."
            ));
        }
        if oc_api_key.is_some() {
            fail(format!(
                "Provider {name}: \"credential: store\" cannot be combined with \"openaiCompat.apiKey\"; the local OpenAI-compatible descriptor declares its own credential."
            ));
        }
        if oc_api_key_env.is_some() {
            fail(format!(
                "Provider {name}: \"credential: store\" cannot be combined with \"openaiCompat.apiKeyEnv\"; the local OpenAI-compatible descriptor declares its own credential."
            ));
        }
        if has_openai_compat {
            fail(format!(
                "Provider {name}: \"credential: store\" cannot be combined with \"openaiCompat\"; the local OpenAI-compatible descriptor marks the provider keyless, so the stored credential would not be enforced."
            ));
        }
        let any_bedrock = api.as_deref() == Some("bedrock-converse-stream")
            || model_values.iter().any(|m| m.get("api").and_then(Value::as_str) == Some("bedrock-converse-stream"));
        if any_bedrock {
            fail(format!(
                "Provider {name}: \"credential: store\" is not supported with \"api: bedrock-converse-stream\" at provider or model level; that API resolves credentials from its AWS credential chain."
            ));
        }
    }
    if pi_native && streaming_idle {
        fail(format!(
            "Provider {name}: \"streamIdleTimeoutMs\" is not supported with \"transport: pi-native\"; configure it on the auth-gateway's upstream model."
        ));
    }
    if model_values.is_empty() {
        let has_overrides = p.get("modelOverrides").and_then(Value::as_object).is_some_and(|o| !o.is_empty());
        let nothing = base_url.is_none()
            && provider_headers.is_none()
            && provider_compat.is_none()
            && api_key.is_none()
            && api_key_env.is_none()
            && credential != Some("store")
            && !disable_strict
            && !p.contains_key("requestTransform")
            && !p.contains_key("cacheRetention")
            && !streaming_idle
            && !has_openai_compat
            && !has_overrides
            && !p.contains_key("discovery");
        if nothing {
            fail(format!(
                "Provider {name}: must specify \"baseUrl\", \"headers\", \"apiKey\", \"compat\", \"requestTransform\", \"cacheRetention\", \"streamIdleTimeoutMs\", \"disableStrictTools\", \"modelOverrides\", \"discovery\", \"openaiCompat\", \"credential: store\", or \"models\""
            ));
        }
    } else {
        if base_url.is_none() {
            fail(format!("Provider {name}: \"baseUrl\" is required when defining custom models."));
        }
        let uses_chain = api.as_deref() == Some("bedrock-converse-stream");
        if !uses_chain && api_key.is_none() && api_key_env.is_none() && credential != Some("store") && auth.as_deref().unwrap_or("apiKey") != "none" {
            fail(format!(
                "Provider {name}: custom models need a credential source, but none is configured. \"auth\" only selects the scheme (\"auth: apiKey\" does not supply a key). Fix by adding \"apiKeyEnv: <ENV_VAR>\" (recommended) or \"apiKey: <literal-key>\", or set \"auth: none\" if the endpoint is genuinely unauthenticated. A key already stored by an earlier provider setup or \"auth login\" is declared with \"credential: store\"."
            ));
        }
    }
    if p.contains_key("discovery") && api.is_none() {
        fail(format!("Provider {name}: \"api\" is required when discovery is enabled at provider level."));
    }
    if let Err(e) = validate_stream_idle_timeouts(name, p, api.as_deref(), base_url.is_some(), has_openai_compat, model_values) {
        fail(e);
    }

    out.providers.insert(
        name.to_string(),
        ProviderAuth {
            api_key: api_key.map(Secret::new),
            api_key_env,
            auth_none: auth.as_deref() == Some("none"),
            auth_header,
            credential_store: credential == Some("store"),
        },
    );
    // 원본 `#loadCustomModels`(`model-registry.ts:4195~4245`)가 디스커버리 공급자를 만들 때 읽는 설정.
    out.configured.insert(
        name.to_string(),
        ConfiguredSpec {
            api: api.clone(),
            base_url: base_url.clone(),
            headers: provider_headers.clone().unwrap_or_default(),
            compat: provider_compat.cloned(),
            discovery: p.get("discovery").cloned(),
            openai_compat: has_openai_compat,
            model_apis: model_values.iter().map(|m| m.get("api").and_then(Value::as_str).map(str::to_string)).collect(),
            model_overrides: p.get("modelOverrides").and_then(Value::as_object).map(|o| o.iter().filter(|(_, v)| v.is_object()).map(|(k, v)| (k.to_lowercase(), v.clone())).collect()).unwrap_or_default(),
            request_transform: provider_rt.clone(),
        },
    );

    for (i, mv) in model_values.iter().enumerate() {
        let mpath = format!("{path}/models/{i}");
        let Value::Object(m) = mv else {
            issues.add(&mpath, format!("Invalid input: expected object, received {}", type_name(mv)));
            continue;
        };
        check_unknown_keys(m, &MODEL_KEYS, &mpath, issues);
        let id = match m.get("id") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            None => {
                issues.add(&format!("{mpath}/id"), "Invalid input: expected string, received undefined");
                continue;
            }
            Some(_) => {
                issues.add(&format!("{mpath}/id"), "Invalid input: expected non-empty string");
                continue;
            }
        };
        let model_name = opt_nonempty_str(m, "name", &mpath, issues).unwrap_or(&id).to_string();
        let model_api = opt_nonempty_str(m, "api", &mpath, issues).map(str::to_string);
        check_api(model_api.as_deref(), &mpath, issues);
        let model_base = opt_nonempty_str(m, "baseUrl", &mpath, issues).map(str::to_string);
        let reasoning = opt_bool(m, "reasoning", &mpath, issues).unwrap_or(false);
        let thinking = parse_thinking(m, &mpath, issues);
        let input = parse_input_list(m, &mpath, issues);
        let cost = parse_cost(m, &mpath, issues);
        let context_window = num_u64(m, "contextWindow", &mpath, false, issues).unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let configured_max = num_u64(m, "maxTokens", &mpath, true, issues);
        let max_tokens = configured_max.unwrap_or(DEFAULT_MAX_TOKENS);
        let model_headers = opt_headers(m, "headers", &mpath, issues);
        let model_compat = opt_object(m, "compat", &mpath, issues);
        let wire = opt_nonempty_str(m, "wireModelId", &mpath, issues).map(str::to_string);
        let model_retention = opt_cache_retention(m, &mpath, issues);
        let model_idle = opt_stream_idle_ms(m, &mpath, issues);
        let model_rt = opt_request_transform(m, &mpath, issues);
        parse_modalities(m, "output", &mpath, issues);
        opt_number(m, "premiumMultiplier", &mpath, issues);
        opt_nonempty_str(m, "contextPromotionTarget", &mpath, issues);

        let Some(api_str) = model_api.or_else(|| effective_api.clone()) else {
            fail(format!("Provider {name}, model {id}: no \"api\" specified. Set at provider or model level."));
            continue;
        };
        if m.contains_key("streamIdleTimeoutMs") && !is_request_transform_api_str(&api_str) {
            fail(format!(
                "Provider {name}, model {id}: model \"streamIdleTimeoutMs\" is only supported with openai-completions or openai-responses APIs."
            ));
        }
        // 원본 `validateProviderConfiguration` 모델 고리: 공급자·모델 `requestTransform`은 openai-completions·responses만,
        // 그 뒤 `contextWindow`·`maxTokens`가 0 이하이면 거절한다.
        for (present, source) in [(p.contains_key("requestTransform"), "provider"), (m.contains_key("requestTransform"), "model")] {
            if present && !is_request_transform_api_str(&api_str) {
                fail(format!(
                    "Provider {name}, model {id}: {source} \"requestTransform\" is only supported with openai-completions or openai-responses APIs."
                ));
            }
        }
        if m.get("contextWindow").and_then(Value::as_f64).is_some_and(|c| c <= 0.0) {
            fail(format!("Provider {name}, model {id}: invalid contextWindow"));
        }
        if m.get("maxTokens").and_then(Value::as_f64).is_some_and(|c| c <= 0.0) {
            fail(format!("Provider {name}, model {id}: invalid maxTokens"));
        }
        let Some(api_enum) = Api::parse(&api_str) else {
            out.unsupported.push(UnsupportedModel { provider: name.to_string(), id, name: model_name, api: api_str });
            continue;
        };
        let headers = resolve_headers(
            &[provider_headers.as_deref().unwrap_or(&[]), model_headers.as_deref().unwrap_or(&[])],
            env,
        );
        let mut model = Model {
            id,
            name: model_name,
            api: api_enum,
            provider: name.to_string(),
            base_url: model_base.or_else(|| base_url.clone()).unwrap_or_default(),
            reasoning,
            input,
            cost,
            context_window,
            max_tokens,
            max_tokens_configured: configured_max.is_some_and(|v| v <= 9_007_199_254_740_991),
            headers,
            compat: merge_compat(&[compat_defaults.as_ref(), strict_compat.as_ref(), provider_compat, model_compat]),
            thinking,
            wire_model_id: wire,
            // 원본 `resolveCustomModelIsOAuth`(`model-registry.ts:1857`): `auth: oauth`이거나 `auth`를 안 적은
            // `anthropic-messages` 모델은 OAuth 요청 형태(Authorization Bearer만)다.
            is_oauth: match auth.as_deref() {
                Some("oauth") => true,
                Some(_) => false,
                None => api_enum == Api::AnthropicMessages,
            },
            apply_patch_tool_type: None,
            long_context_pricing: None,
            // 원본 `buildCustomModelOverlay`: 보존은 모델 값 ?? 공급자 값, 유휴 시간은 openai-completions·responses만.
            cache_retention: model_retention.or(provider_retention),
            stream_idle_timeout_ms: if configured_discovery::is_request_transform_api(api_enum) { model_idle.or(provider_idle) } else { None },
            // 원본 `buildCustomModel`(`model-registry.ts:1903`): `mergeRequestTransform(공급자, 모델)`.
            request_transform: RequestTransform::merge(provider_rt.as_ref(), model_rt.as_ref()),
            context_promotion_target: m.get("contextPromotionTarget").and_then(Value::as_str).map(str::to_string),
        };
        // 원본 `#finalizeModels`(`model-registry.ts:6353`): 선언된 thinking을 되살린 뒤 `reasoningEffortMap`이 있으면 그 키로,
        // 없으면 `enrichModelThinking`(`model-thinking.ts:213`)으로 정한다. reasoning 조절이 없는 전송이면 thinking을 버리고,
        // 조절이 있는 추론 모델에 thinking이 없으면 규칙대로 추론한다(`--list-models`의 단계 열).
        model.thinking = configured_discovery::finalize_thinking(&model, m.get("thinking").filter(|t| t.is_object()).cloned());
        let spec = StaticSpec {
            name: m.contains_key("name"),
            reasoning: m.contains_key("reasoning"),
            thinking: m.contains_key("thinking"),
            input: m.contains_key("input"),
            cost: m.contains_key("cost"),
            context_window: m.contains_key("contextWindow"),
            max_tokens: configured_max.is_some(),
        };
        out.static_specs.insert((name.to_string(), model.id.clone()), (model.clone(), spec, m.get("thinking").filter(|t| t.is_object()).cloned()));
        out.models.push(model);
    }
    match sem {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn is_request_transform_api_str(api: &str) -> bool {
    matches!(api, "openai-completions" | "openai-responses")
}

/// 원본 `validateProviderConfiguration`(`model-registry.ts:640`)의 `streamIdleTimeoutMs` 검사(공급자·`modelOverrides`).
/// 모델별 검사는 모델을 만들 때 한다. 디스커버리 `apiByModelPrefix`·모델 id 계열 판정으로 정하는 재정의 api는 보지 않는다
/// (그런 재정의는 원본처럼 디스커버리 뒤로 검사를 미루고, 적용 때 맞지 않는 api면 버린다).
fn validate_stream_idle_timeouts(name: &str, p: &Map<String, Value>, api: Option<&str>, has_base_url: bool, openai_compat: bool, models: &[Value]) -> Result<(), String> {
    let only = |what: &str| format!("Provider {name}: {what} is only supported with openai-completions or openai-responses APIs.");
    let not_built_in = |what: &str| format!("Provider {name}: {what} requires an OpenAI-compatible \"api\" when the provider is not built in.");
    let bundled_apis: Vec<&str> = catalog::bundled_provider(name).iter().map(|m| m.api.as_str()).collect();
    let model_apis: Vec<Option<String>> = models.iter().map(|m| m.get("api").and_then(Value::as_str).map(str::to_string)).collect();
    let configured_api = api.map(str::to_string).or_else(|| openai_compat.then(|| "openai-completions".to_string()));
    let discovery_api = api.map(str::to_string).or_else(|| configured_discovery::dominant_openai_family_api(&model_apis)).or_else(|| openai_compat.then(|| "openai-completions".to_string()));
    let explicit_discovery = p.get("discovery").filter(|d| !d.is_null());
    let implicit_discovery = explicit_discovery.is_none()
        && (openai_compat
            || (name != "vllm" && name != "sglang" && discovery_api.as_deref().is_some_and(configured_discovery::is_openai_family_api) && has_base_url));
    // 원본 `assertStreamIdleTimeoutSupportedForKnownProvider`·`assertRequestTransformSupportedForKnownProvider`.
    let known_provider = |what: &str, any: bool| -> Result<(), String> {
        if bundled_apis.is_empty() {
            return Err(not_built_in(what));
        }
        let ok = if any { bundled_apis.iter().any(|a| is_request_transform_api_str(a)) } else { bundled_apis.iter().all(|a| is_request_transform_api_str(a)) };
        if ok { Ok(()) } else { Err(only(what)) }
    };
    let models_list = explicit_discovery.map_or(implicit_discovery, |d| d.get("type").and_then(Value::as_str) == Some("openai-models-list"));
    let has_discovery = explicit_discovery.is_some() || implicit_discovery;
    // 원본 `resolveModelApiOverrideFromDiscovery`(`model-registry.ts:516`): 접두 라우팅 → (models-list면) id 계열 판정.
    let discovery_override_api = |mid: &str, allow_id: bool| -> Option<String> {
        let provider_api = discovery_api.as_deref()?;
        if !has_discovery {
            return None;
        }
        let lower = mid.to_lowercase();
        let mut best: Option<(usize, &str)> = None;
        for (prefix, a) in explicit_discovery.and_then(|d| d.get("apiByModelPrefix")).and_then(Value::as_object).into_iter().flatten() {
            let pl = prefix.to_lowercase();
            let len = pl.encode_utf16().count();
            if lower.starts_with(&pl) && best.is_none_or(|(l, _)| len > l)
                && let Some(a) = a.as_str()
            {
                best = Some((len, a));
            }
        }
        if let Some((_, a)) = best {
            return Some(a.to_string());
        }
        if models_list && allow_id {
            match configured_discovery::detect_api_family(mid, "") {
                Some("anthropic-messages") => return Some("anthropic-messages".to_string()),
                Some(_) if configured_discovery::is_openai_family_api(provider_api) => return Some(provider_api.to_string()),
                Some(_) => return Some("openai-completions".to_string()),
                None => {}
            }
        }
        None
    };
    if let Some(overrides) = p.get("modelOverrides").and_then(Value::as_object) {
        for (mid, ov) in overrides {
            let configured = models.iter().find(|m| m.get("id").and_then(Value::as_str).is_some_and(|i| i.to_lowercase() == mid.to_lowercase()));
            let bundled_api = catalog::bundled_provider(name).iter().find(|m| m.id.to_lowercase() == mid.to_lowercase()).map(|m| m.api.clone());
            if !ov.get("streamIdleTimeoutMs").is_none_or(Value::is_null) {
                let defer = configured.is_none() && models_list && bundled_api.is_none();
                let effective = match configured {
                    Some(m) => m.get("api").and_then(Value::as_str).map(str::to_string).or_else(|| api.map(str::to_string)),
                    None => bundled_api.clone().or_else(|| if defer { None } else { configured_api.clone() }),
                };
                match effective {
                    Some(a) if !is_request_transform_api_str(&a) => {
                        return Err(format!(
                            "Provider {name}, model {mid}: modelOverrides \"streamIdleTimeoutMs\" is only supported with openai-completions or openai-responses APIs."
                        ));
                    }
                    Some(_) => {}
                    None if !defer => known_provider(&format!("modelOverrides {mid} \"streamIdleTimeoutMs\""), false)?,
                    None => {}
                }
            }
            // 원본 같은 고리의 `requestTransform` 검사: 정의한 모델 api → (정의한 모델이면) 공급자 api → 발견 판정 → 번들 → 공급자 api.
            if ov.get("requestTransform").is_some_and(Value::is_object) {
                let effective = match configured {
                    Some(m) => m.get("api").and_then(Value::as_str).map(str::to_string).or_else(|| api.map(str::to_string)),
                    None => discovery_override_api(mid, true).or(bundled_api).or_else(|| api.map(str::to_string)),
                };
                match effective {
                    Some(a) if !is_request_transform_api_str(&a) => {
                        return Err(format!(
                            "Provider {name}, model {mid}: modelOverrides \"requestTransform\" is only supported with openai-completions or openai-responses APIs."
                        ));
                    }
                    Some(_) => {}
                    None => known_provider("modelOverrides \"requestTransform\"", false)?,
                }
            }
        }
    }
    // 원본 공급자 `requestTransform` 검사(`model-registry.ts:818`).
    if p.get("requestTransform").is_some_and(Value::is_object) {
        if let Some(a) = api
            && !is_request_transform_api_str(a)
        {
            return Err(only("\"requestTransform\""));
        }
        if api.is_none() && models.is_empty() {
            known_provider("\"requestTransform\"", false)?;
        }
    }
    if !p.contains_key("streamIdleTimeoutMs") {
        return Ok(());
    }
    let compatible_bundled = bundled_apis.iter().any(|a| is_request_transform_api_str(a));
    let compatible_model = models.iter().any(|m| m.get("api").and_then(Value::as_str).or(api).is_some_and(is_request_transform_api_str));
    let compatible_discovery = openai_compat
        || explicit_discovery.is_some_and(|d| {
            configured_api.as_deref().is_some_and(is_request_transform_api_str)
                || d.get("apiByModelPrefix").and_then(Value::as_object).is_some_and(|o| o.values().any(|v| v.as_str().is_some_and(is_request_transform_api_str)))
        });
    let compatible_route = compatible_discovery || implicit_discovery;
    if !models.is_empty() {
        if !compatible_model && !compatible_bundled && !compatible_route {
            return Err(only("\"streamIdleTimeoutMs\""));
        }
    } else if !compatible_bundled && !compatible_route {
        if !bundled_apis.is_empty() {
            known_provider("\"streamIdleTimeoutMs\"", true)?;
        } else if let Some(a) = &configured_api {
            if !is_request_transform_api_str(a) {
                return Err(only("\"streamIdleTimeoutMs\""));
            }
        } else {
            known_provider("\"streamIdleTimeoutMs\"", true)?;
        }
    }
    Ok(())
}

/// 유효한 thinking 접미(`inherit`/`off` 포함).
fn is_thinking_suffix(s: &str) -> bool {
    matches!(s, "inherit" | "off") || Effort::parse(s).is_some()
}

fn is_alias_id(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    let b = id.as_bytes();
    let has_date = b.len() > 9 && b.get(b.len() - 9) == Some(&b'-') && b.iter().rev().take(8).all(u8::is_ascii_digit);
    !has_date
}

/// `*`와 `?`만 지원하는 glob 매칭(대소문자는 호출자가 맞춘다).
fn glob_match(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest)) => (0..=text.len()).any(|i| glob_match(rest, text.get(i..).unwrap_or(&[]))),
        Some((c, rest)) => match text.split_first() {
            Some((t, trest)) => (*c == '?' || c == t) && glob_match(rest, trest),
            None => false,
        },
    }
}

/// `--models`·`enabledModels`가 푼 한 항목(원본 `ScopedModel`).
#[derive(Debug, Clone)]
pub struct ScopedModel {
    pub model: Model,
    /// 선택자 접미사가 준 thinking 단계(`off`는 `None`).
    pub thinking: Option<Effort>,
    /// 선택자에 thinking 접미사가 명시됐는가(`inherit`는 명시로 세지 않는다).
    pub explicit: bool,
}

/// 모델 레지스트리.
#[derive(Debug, Clone)]
pub struct ModelRegistry {
    models: Vec<Model>,
    unsupported: Vec<UnsupportedModel>,
    model_bindings: Option<Value>,
    profiles: Option<Value>,
    equivalence: Option<Value>,
    providers: BTreeMap<String, ProviderAuth>,
    env: CredentialEnv,
    /// 번들 카탈로그에서 가용한 모델 전체(카탈로그 순서). `models`에는 이 중 전송 API가 3종인 것만 들어 있다.
    bundled_listing: Vec<ListedModel>,
    /// `models` 앞쪽 몇 개가 models.yml 모델인가.
    yml_count: usize,
    /// 암묵 로컬 provider에서 찾은 모델(`add_discovered`).
    discovered: Vec<ListedModel>,
    /// settings `disabledProviders`.
    disabled: Vec<String>,
    /// settings `modelProviderOrder`(소문자·중복 제거).
    provider_order: Vec<String>,
    /// `agent.db`의 비활성이 아닌 저장 자격 증명.
    stored: Vec<StoredCredential>,
    /// `agent.db` 경로. 만료된 저장 OAuth 자격의 갱신(`set_oauth_refresh_hook`)이 쓴다. 파일 없이 만든 레지스트리는 비어 있다.
    agent_db: std::path::PathBuf,
    /// 생성 시 절대 경로로 고정한 `models.yml` 경로(#8235).
    models_path: std::path::PathBuf,
    /// 생성 시 절대 경로로 고정한 `models.db` 경로(#8235).
    cache_db_path: std::path::PathBuf,
    /// 자격 없이 쓰는 공급자 집합(`auth: none`·암묵 로컬·`allowUnauthenticated` 설명자, #7795).
    keyless_providers: std::collections::HashSet<String>,
    /// 직전 발견에 사용한 공급자별 키(오프라인 새로 고침 재사용, `e913626aac`).
    provider_evidence_api_keys: HashMap<String, String>,
    /// 직전 발견의 공급자별 `(auth_generation, endpoint)` 증거(`e913626aac`).
    descriptor_discovery_evidence: HashMap<String, (String, String)>,
    /// models.yml 공급자별 디스커버리 원본 설정.
    configured: BTreeMap<String, ConfiguredSpec>,
    /// models.yml 공급자별 번들 모델 재정의(원본 `#providerOverrides`).
    provider_overrides: BTreeMap<String, ProviderOverride>,
    /// models.yml 정적 모델의 원형과 직접 적은 필드(키: provider·id).
    static_specs: HashMap<(String, String), (Model, StaticSpec, Option<Value>)>,
    /// 수락된 모델 프리셋 레지스트리(`<agentDir>/model-presets`). 원본 `#acceptedPresets`.
    registry: std::sync::Arc<crate::model_presets::Accepted>,
    /// models.yml을 읽지 못한 오류(원본 `#loadCustomModels`의 `error`). 원본처럼 레지스트리는 models.yml 없이 만든다.
    models_error: Option<String>,
}

/// 만료된 저장 OAuth 자격을 갱신해 `agent.db`에 다시 쓰고 새 API 키를 돌려주는 훅(`agent_db`, 공급자). 네트워크·SQLite 쓰기가 필요해
/// 이 크레이트가 아닌 실행 파일(`gjc-cli`)이 시작할 때 심는다. 원본은 `AuthStorage.getApiKey`가 요청 직전에 갱신한다.
/// 세 번째 인수는 시도할 행 id 차례(사용량 순위·막힘 거르기를 마친 후보). 비어 있으면 훅이 기본 차례로 세운다.
pub type OAuthRefreshHook = fn(&std::path::Path, &str, &[i64]) -> Option<String>;
static OAUTH_REFRESH_HOOK: std::sync::OnceLock<OAuthRefreshHook> = std::sync::OnceLock::new();

pub fn set_oauth_refresh_hook(hook: OAuthRefreshHook) {
    let _ = OAUTH_REFRESH_HOOK.set(hook);
}

/// 모델 관리자로 자격 있는 공급자의 목록을 새로 고쳐 목록 표현으로 돌려준다(공급자마다 한 스레드, 원본 `Promise.all`).
/// 원본 `#applyHardcodedModelPolicies` → `#applyModelOverrides` → `#finalizeModels` 순서다
/// (`model-registry.ts:4849~4863`): `gpt-5.4`(github-copilot·jetbrains-junie 제외)는 컨텍스트 1M.
fn refresh_cloud_providers(models_db: &std::path::Path, inputs: Vec<crate::model_manager::ProviderDiscovery>, overrides: &HashMap<String, Map<String, Value>>) -> Vec<ListedModel> {
    use crate::model_manager::{ModelsDev, ReqwestHttp, Strategy, discover_provider};
    if inputs.is_empty() {
        return Vec::new();
    }
    let http: std::sync::Arc<dyn crate::model_manager::Http> = std::sync::Arc::new(ReqwestHttp);
    let dev = ModelsDev::global();
    let results: Vec<Vec<crate::model_json::ModelObj>> = std::thread::scope(|s| {
        let handles: Vec<_> = inputs.iter().map(|d| s.spawn(|| discover_provider(http.clone(), dev, models_db, d, Strategy::Online).unwrap_or_default())).collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut out = Vec::new();
    for (d, models) in inputs.iter().zip(results) {
        // 원본 `refresh`의 `currentBuiltInDiscovered` 거르기(`model-registry.ts:4630`): 증거 주소는 첫 발견 모델의 baseUrl이고,
        // 공급자 발견 주소(`#getProviderBaseUrlForDiscovery`)와 다르면 그 공급자의 발견 모델은 하나도 합치지 않는다.
        // 예: glm-zcode는 요청 주소를 `ZCODE_PLAN_ANTHROPIC_BASE_URL`로 바꾸지만 발견 주소는 번들 주소 그대로라 발견 모델이 버려진다.
        let evidence = models.first().and_then(|m| m.get("baseUrl")).and_then(Value::as_str).or(d.base_url.as_deref()).map(crate::model_manager::normalize_discovery_evidence_endpoint);
        let current = d.base_url.as_deref().map(crate::model_manager::normalize_discovery_evidence_endpoint);
        let kept = models.into_iter().filter(|m| {
            let model_endpoint = current.clone().unwrap_or_else(|| crate::model_manager::normalize_discovery_evidence_endpoint(m.get("baseUrl").and_then(Value::as_str).unwrap_or_default()));
            evidence.as_deref() == Some(model_endpoint.as_str())
        });
        out.extend(convert_cloud_models(&d.provider, kept, overrides));
    }
    out
}

/// 공급자 전송 재정의(요청 주소·헤더·compat·캐시 보존·유휴 감시 시간).
type Transport = (Option<String>, BTreeMap<String, String>, Option<Map<String, Value>>, Option<CacheRetention>, Option<u64>, Option<RequestTransform>);

/// 원본 `#applyProviderTransportOverride` 뒤 `#finalizeModels` → `enrichModelThinking`: 바뀐 주소가 감사된 추론 전송이 아니면
/// (예: `GROQ_BASE_URL`이 사설 프록시) 추론 조절이 없는 것으로 보고 thinking을 떼다(`--list-models`의 thinking 열이 `yes`).
fn apply_transport_and_enrich(lm: &mut ListedModel, (base, headers, compat, retention, idle, rt): &Transport) {
    configured_discovery::apply_provider_transport(lm, base.as_deref(), headers, compat.as_ref());
    configured_discovery::apply_provider_retention_idle(lm, *retention, *idle, rt.as_ref());
    enrich_thinking(lm);
}

/// 원본 `#finalizeModels` → `enrichModelThinking`: 요청 주소·전송이 추론 조절을 지원하지 않으면 thinking을 뗀다.
fn enrich_thinking(lm: &mut ListedModel) {
    if let Some(m) = &mut lm.model
        && m.thinking.is_some()
        && !catalog::supports_reasoning_control(m)
    {
        m.thinking = None;
        lm.thinking = None;
        lm.thinking_levels.clear();
        lm.explicit_levels = false;
    }
}

/// 표준 공급자의 발견·캐시 모델을 목록 항목으로 바꾼다: 공급자 id 고정, 빈 속성 제거, 하드코딩 정책, models.yml 모델별 재정의.
fn convert_cloud_models(provider: &str, models: impl IntoIterator<Item = crate::model_json::ModelObj>, overrides: &HashMap<String, Map<String, Value>>) -> Vec<ListedModel> {
    let per_provider = overrides.get(provider);
    let mut out = Vec::new();
    for mut m in models {
        // `provider`는 공급자 id로 고정하고, `undefined`로 둔 속성은 뺀다.
        m.insert("provider".into(), Value::from(provider));
        m.retain(|_, v| !v.is_null());
        if m.get("id").and_then(Value::as_str) == Some("gpt-5.4") && provider != "github-copilot" && provider != "jetbrains-junie" {
            m.insert("contextWindow".into(), Value::from(1_000_000));
        }
        if let Some(ov) = per_provider
            .and_then(|o| m.get("id").and_then(Value::as_str).map(str::to_lowercase).and_then(|id| o.get(&id)))
            .and_then(Value::as_object)
            .cloned()
        {
            configured_discovery::apply_model_override(&mut m, &ov);
            m = crate::model_policy::finalize_model_thinking(m);
        }
        // 발견 모델은 자기 주소(예: 사설 프록시)로 감사 여부를 다시 판정한다.
        if let Some(mut lm) = catalog::convert_value(&Value::Object(m)) {
            enrich_thinking(&mut lm);
            out.push(lm);
        }
    }
    out
}

/// 상대 경로를 생성 시점의 `current_dir()` 기준 절대 경로로 고정한다(#8235).
fn pin_absolute_path(path: &std::path::Path) -> std::path::PathBuf {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
}

/// 원본 `PROVIDER_DESCRIPTORS`의 순서(암묵 로컬 공급자와 아직 옮기지 않은 github-copilot·cursor·kiro 제외), 이어서 특수 공급자
/// (`#specialProviderDescriptors`: openai-codex). 새로 고침은 `model_manager::is_refresh_provider`인 것만 한다.
const CLOUD_DISCOVERY_ORDER: [&str; 49] = [
    "anthropic", "alibaba-token-plan", "openai", "opencodex", "groq", "huggingface", "cerebras", "fireworks", "firepass", "fugu", "xai", "deepseek",
    "deepinfra", "mistral", "nvidia", "nanogpt", "opencode-zen", "opencode-go", "commandcode-goat", "openrouter", "kilo", "vercel-ai-gateway",
    "ollama-cloud", "cloudflare-ai-gateway", "kimi-code", "qwen-portal", "synthetic", "venice", "litellm", "vllm", "sglang", "moonshot", "qianfan",
    "together", "xiaomi", "xiaomi-token-plan-ams", "xiaomi-token-plan-cn", "xiaomi-token-plan-sgp", "zenmux", "opengateway", "bizrouter", "mara",
    "zai", "glm-zcode", "jetbrains-junie", "devin", "agy", "google", "openai-codex",
];

/// 원본 설명자의 `allowUnauthenticated`(자격 없이도 찾는 공급자). 자격이 하나도 없으면 증거는 `credentialless:<id>`다.
const KEYLESS_DESCRIPTORS: [&str; 5] = ["opencodex", "vllm", "sglang", "devin", "agy"];
/// 암묵 로컬 공급자 5종(`#addImplicitDiscoverableProviders`).
const IMPLICIT_LOCAL_PROVIDERS: [&str; 5] = ["ollama", "llama.cpp", "lm-studio", "omlx", "rapid-mlx"];

/// 원본 `#mergeRegistryModelMetadata`(`model-registry.ts:3650`)를 한 공급자의 기본 목록에 적용한다.
/// 같은 provider/id가 있으면 레지스트리 메타데이터가 이기고(api가 다르면 이름·비용·한도만), 요청 경로(baseUrl·헤더·OAuth 여부)는
/// 기존 값을 지킨다. 새 id는 같은 api의 기존 모델(템플릿)에서 요청 경로를 물려받고, 템플릿이 없거나 서로 다르면 버린다.
/// 미구현: models.yml 공급자 재정의의 `api`(Rust 재정의에는 api가 없어 `explicitTransportMatches`는 늘 거짓이다).
fn merge_registry_models(base: &mut Vec<ListedModel>, presets: &[&Value]) {
    let mut index: HashMap<(String, String), usize> = base.iter().enumerate().map(|(i, m)| ((m.provider.clone(), m.id.clone()), i)).collect();
    for preset in presets {
        let Some(id) = preset.get("id").and_then(Value::as_str) else { continue };
        let Some(provider) = preset.get("provider").and_then(Value::as_str) else { continue };
        let api = preset.get("api").and_then(Value::as_str).unwrap_or_default();
        let has_thinking = preset.get("thinking").is_some();
        match index.get(&(provider.to_string(), id.to_string())).copied() {
            Some(i) => {
                let existing = &base[i];
                let full = existing.api == api;
                let compat = existing.model.as_ref().map(|m| m.compat.clone()).unwrap_or(Value::Null);
                let Some(mut registry) = hydrate_registry_preset(preset, existing.model.as_ref(), compat, full) else { continue };
                apply_hardcoded_context_policy(&mut registry);
                let mut merged = existing.clone();
                merged.name = registry.name.clone();
                merged.cost_input = registry.cost_input;
                merged.cost_cache_read = registry.cost_cache_read;
                merged.context_window = registry.context_window;
                merged.max_tokens = registry.max_tokens;
                if full {
                    merged.reasoning = registry.reasoning;
                    merged.images = registry.images;
                    if has_thinking {
                        merged.thinking = registry.thinking.clone();
                        merged.thinking_levels = registry.thinking_levels.clone();
                        merged.explicit_levels = registry.explicit_levels;
                    }
                }
                if let (Some(m), Some(r)) = (merged.model.as_mut(), registry.model.as_ref()) {
                    m.name = r.name.clone();
                    m.cost = r.cost;
                    m.context_window = r.context_window;
                    m.max_tokens = r.max_tokens;
                    if full {
                        m.reasoning = r.reasoning;
                        m.input = r.input.clone();
                        m.compat = r.compat.clone();
                        if has_thinking {
                            m.thinking = r.thinking.clone();
                        }
                    }
                }
                base[i] = merged;
            }
            None => {
                let templates: Vec<&Model> = base.iter().filter(|m| m.provider == provider && m.api == api).filter_map(|m| m.model.as_ref()).collect();
                let Some(first) = templates.first().copied() else { continue };
                if !templates.iter().all(|m| m.base_url == first.base_url && m.headers == first.headers && m.is_oauth == first.is_oauth) {
                    continue;
                }
                // 원본 `commonRegistryTransportCompat`: 모든 템플릿이 같은 값으로 가진 compat 키만 물려준다.
                let mut common = Map::new();
                if let Some(first_compat) = first.compat.as_object() {
                    for (key, value) in first_compat {
                        if templates.iter().all(|m| m.compat.get(key) == Some(value)) {
                            common.insert(key.clone(), value.clone());
                        }
                    }
                }
                let Some(mut lm) = hydrate_registry_preset(preset, Some(first), Value::Object(common), true) else { continue };
                apply_hardcoded_context_policy(&mut lm);
                index.insert((lm.provider.clone(), lm.id.clone()), base.len());
                base.push(lm);
            }
        }
    }
}

/// 레지스트리 프리셋에 요청 경로(baseUrl·헤더·OAuth 여부)를 실어 목록 모델로 바꾼다. `merge_compat`이면 프리셋 compat을 그 위에 덮는다.
fn hydrate_registry_preset(preset: &Value, transport: Option<&Model>, inherited_compat: Value, merge_compat: bool) -> Option<ListedModel> {
    let mut value = preset.as_object()?.clone();
    let mut compat = inherited_compat.as_object().cloned().unwrap_or_default();
    if merge_compat && let Some(own) = preset.get("compat").and_then(Value::as_object) {
        compat.extend(own.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    if compat.is_empty() {
        value.remove("compat");
    } else {
        value.insert("compat".into(), Value::Object(compat));
    }
    if let Some(t) = transport {
        value.insert("baseUrl".into(), Value::String(t.base_url.clone()));
        value.insert("isOAuth".into(), Value::Bool(t.is_oauth));
    }
    let mut lm = catalog::convert_value(&Value::Object(value))?;
    if let (Some(m), Some(t)) = (lm.model.as_mut(), transport) {
        m.headers = t.headers.clone();
        m.apply_patch_tool_type = t.apply_patch_tool_type.clone();
        m.wire_model_id = t.wire_model_id.clone();
    }
    Some(lm)
}

/// 원본 `#applyHardcodedModelPolicies`(`model-registry.ts:6492`): github-copilot·jetbrains-junie 말고는 gpt-5.4를 1M으로 둔다.
fn apply_hardcoded_context_policy(lm: &mut ListedModel) {
    if lm.id == "gpt-5.4" && lm.provider != "github-copilot" && lm.provider != "jetbrains-junie" {
        lm.context_window = 1_000_000;
        if let Some(m) = lm.model.as_mut() {
            m.context_window = 1_000_000;
        }
    }
}

impl ModelRegistry {
    /// `<agentDir>/models.yml`을 읽는다. 파일이 없으면 빈 레지스트리.
    pub fn load(paths: &Paths) -> Result<ModelRegistry, String> {
        let env = CredentialEnv::from_paths(paths);
        Self::load_with_env(paths, env)
    }

    /// `--list-models`용: settings(`disabledProviders`·`modelProviderOrder`)를 읽지 않는다.
    /// 원본은 이 명령에서 `Settings.init` 전에 레지스트리를 만들어(`main.ts:2234` < `2273`) 두 설정이 모두 기본값이다(실측으로 확인).
    pub fn load_for_list(paths: &Paths) -> Result<ModelRegistry, String> {
        Self::load_inner(paths, CredentialEnv::from_paths(paths), false)
    }

    /// 환경 조회기를 주입해 읽는다(테스트·임베딩용).
    pub fn load_with_env(paths: &Paths, env: CredentialEnv) -> Result<ModelRegistry, String> {
        Self::load_inner(paths, env, true)
    }

    fn load_inner(paths: &Paths, env: CredentialEnv, with_settings: bool) -> Result<ModelRegistry, String> {
        // 상대 경로는 생성 시점에 한 번만 절대 경로로 고정한다(#8235).
        let file = pin_absolute_path(&paths.models_yml());
        let cache_db_path = file.with_file_name("models.db");
        let agent_db_path = pin_absolute_path(&paths.agent_db());
        // 원본 `parseModelsConfigSnapshot`·`#loadCustomModels`: models.yml이 깨졌으면 그 설정만 버리고 오류를 남긴다.
        // 인쇄 모드는 조용히 번들 모델로 돌고, 대화형은 시작 알림으로 보인다(`main.ts:2810`).
        let (text, read_error) = match std::fs::read_to_string(&file) {
            Ok(t) => (t, None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
            Err(e) => (String::new(), Some(format!("Failed to load config file models, Unexpected error: {e}"))),
        };
        // 있는 파일이 비었거나 주석뿐이면 원본 `YAML.parse`가 `null`을 돌려주고 스키마 검사가 실패한다(파일이 없을 때만 빈 설정이다).
        let null_root = read_error.is_none()
            && file.exists()
            && serde_yaml_ng::from_str::<Value>(text.trim()).is_ok_and(|v| v.is_null());
        let mut registry = match Self::from_yaml(&text, env.clone()) {
            Ok(r) if null_root => {
                let mut r = r;
                r.models_error = Some("Failed to load config file models, Schema error: root: Invalid input: expected object, received null".to_string());
                r
            }
            Ok(r) => r,
            Err(e) => {
                let mut r = Self::from_yaml("", env)?;
                r.models_error = Some(e);
                r
            }
        };
        if read_error.is_some() {
            registry.models_error = read_error;
        }
        registry.models_path = file;
        registry.cache_db_path = cache_db_path;
        if with_settings {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let settings = crate::settings::Settings::load(paths, &cwd);
            registry.disabled = settings.disabled_providers(&cwd, paths.home());
            registry.provider_order = settings.string_list("modelProviderOrder", &cwd, paths.home()).iter().map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).fold(Vec::new(), |mut acc, p| {
                if !acc.contains(&p) {
                    acc.push(p);
                }
                acc
            });
        }
        // #7795: 첫 정적 적재 시점에 자격 없는 설명자 공급자를 등록해 오프라인·서브에이전트에서도 인증된 것으로 센다.
        registry.register_credentialless_descriptor_providers();
        registry.registry = std::sync::Arc::new(crate::model_presets::load_accepted(paths.agent_dir()));
        let disabled = registry.disabled.clone();
        registry.add_bundled(&agent_db_path, &disabled);
        registry.load_cached_standard();
        registry.load_cached_configured();
        Ok(registry)
    }

    /// 원본 `#registerCredentiallessDescriptorProviders`(#7795): `disabledProviders`와 `models.yml` 설정 공급자를 뺀
    /// 자격 없는 설명자·암묵 로컬 공급자 및 `auth: none` 설정 공급자를 `keyless_providers`에 등록한다.
    fn register_credentialless_descriptor_providers(&mut self) {
        self.keyless_providers.clear();
        for (provider, pa) in &self.providers {
            if pa.auth_none && !self.disabled.iter().any(|d| d == provider) {
                self.keyless_providers.insert(provider.clone());
            }
        }
        for &provider in KEYLESS_DESCRIPTORS.iter().chain(IMPLICIT_LOCAL_PROVIDERS.iter()) {
            if !self.disabled.iter().any(|d| d == provider) && !self.providers.contains_key(provider) {
                self.keyless_providers.insert(provider.to_string());
            }
        }
    }

    /// 생성 시 절대 경로로 고정한 `models.yml` 경로(#8235).
    pub fn models_path(&self) -> &std::path::Path {
        &self.models_path
    }

    /// 생성 시 절대 경로로 고정한 `models.db` 경로(#8235).
    pub fn cache_db_path(&self) -> &std::path::Path {
        &self.cache_db_path
    }

    /// 원본 `ModelRegistry.getActiveProviders()`(`model-registry.ts:7287`)의 정적 근사: 쓸 수 있는 모델이 하나라도 있는 공급자와 연결 종류.
    /// 끈 공급자는 뺀다. `auth: none` 공급자와 자격 없는 로컬·설명자 공급자는 `credentialless`, 나머지는 `credential`.
    /// 같은 공급자가 둘이면 `credential`이 이기고, 공급자 id는 UTF-8 바이트 순서로 센다(`sdk/providers.ts` `projectActiveProviderDescriptors`).
    pub fn active_providers(&self) -> Vec<(String, &'static str)> {
        let mut active: BTreeMap<String, &'static str> = BTreeMap::new();
        let providers = self.models.iter().map(|m| m.provider.as_str()).chain(self.unsupported.iter().map(|m| m.provider.as_str()));
        for provider in providers {
            if self.disabled.iter().any(|d| d == provider) {
                continue;
            }
            let none = self.providers.get(provider).is_some_and(|p| p.auth_none);
            let kind = if none || (self.keyless_providers.contains(provider) && !self.has_auth(provider)) {
                "credentialless"
            } else {
                "credential"
            };
            // 자격이 필요한 공급자는 자격이 풀려야 쓸 수 있다(원본 `#isModelAvailable`).
            if kind == "credential" && !self.has_auth(provider) {
                continue;
            }
            let entry = active.entry(provider.to_string()).or_insert(kind);
            if kind == "credential" {
                *entry = kind;
            }
        }
        active.into_iter().collect()
    }

    /// 번들 카탈로그의 가용 모델을 더한다. 원본 `getAvailable()`(`model-registry.ts:7138`, `#isModelAvailable` 6690):
    /// 끈 provider가 아니고 자격(저장·환경·models.yml)이 있는 모델만. models.yml에 같은 provider/id가 있으면 그쪽이 이긴다.
    fn add_bundled(&mut self, agent_db: &std::path::Path, disabled: &[String]) {
        self.stored = sqlite_ro::active_credentials(agent_db);
        self.agent_db = agent_db.to_path_buf();
        let configured: std::collections::HashSet<(String, String)> = self
            .models
            .iter()
            .map(|m| (m.provider.clone(), m.id.clone()))
            .chain(self.unsupported.iter().map(|m| (m.provider.clone(), m.id.clone())))
            .collect();
        self.yml_count = self.models.len();
        let mut add_models = Vec::new();
        let mut add_listed = Vec::new();
        let overrides = self.override_index();
        // 원본 `#mergeRegistryModelMetadata`(`model-registry.ts:3650`)에 줄 레지스트리 프리셋(공급자별, 받은 차례).
        let registry = self.registry.clone();
        let mut presets_by_provider: HashMap<&str, Vec<&Value>> = HashMap::new();
        for preset in &registry.presets {
            if let Some(provider) = preset.get("provider").and_then(Value::as_str) {
                presets_by_provider.entry(provider).or_default().push(preset);
            }
        }
        // 자격 없는·끈 공급자는 번들 항목을 변환조차 하지 않는다(카탈로그 4천여 개를 매 시작마다 바꾸지 않게).
        for provider in catalog::bundled_providers() {
            if disabled.iter().any(|d| d == provider) || !self.has_auth(provider) {
                continue;
            }
            let per_provider = overrides.get(provider);
            // 원본 `#resolveProviderOverride`(`model-registry.ts:6197`): yml 공급자 재정의의 `baseUrl`이 우선이고,
            // 없으면 `<NAME>_BASE_URL` 계열 환경 주소가 번들 모델의 요청 주소를 바꾼다.
            let transport = self.provider_transport(provider);
            let mut base: Vec<ListedModel> = catalog::bundled_provider(provider)
                .iter()
                .map(|lm| {
                    let mut lm = lm.clone();
                    if let Some(t) = &transport {
                        apply_transport_and_enrich(&mut lm, t);
                    }
                    lm
                })
                .collect();
            if let Some(presets) = presets_by_provider.get(provider) {
                merge_registry_models(&mut base, presets);
            }
            for mut lm in base {
                if configured.contains(&(lm.provider.clone(), lm.id.clone())) {
                    // 원본 `#mergeCustomModels`(`model-registry.ts:3755`): 같은 provider/id면 정적 모델이 자리를
                    // 차지하되, 정적이 직접 적지 않은 필드(name·reasoning·thinking·input·cost·contextWindow·maxTokens)는
                    // 번들 값을 물려받는다. `applyModelOverrides`는 그 뒤에 다시 돈다.
                    if let Some((stat, spec, declared)) = self.static_specs.get(&(lm.provider.clone(), lm.id.clone())).cloned()
                        && let Some(slot) = self.models.iter().take(self.yml_count).position(|x| x.provider == lm.provider && x.id == lm.id)
                        && let Some(base) = &lm.model
                    {
                        let mut merged = configured_discovery::overlay_static(base, &stat, &spec);
                        if let Some(ov) = per_provider.and_then(|o| o.get(&lm.id.to_lowercase())).and_then(Value::as_object) {
                            configured_discovery::apply_override_to_model(&mut merged, ov, declared);
                        }
                        self.models[slot] = merged;
                    }
                    continue;
                }
                // 원본 `#applyModelOverrides`(`model-registry.ts:3531`): 번들 모델도 덮어쓴다.
                if let Some(ov) = per_provider.and_then(|o| o.get(&lm.id.to_lowercase())).and_then(Value::as_object) {
                    configured_discovery::apply_override_to_listed(&mut lm, ov);
                }
                if let Some(m) = &lm.model {
                    add_models.push(m.clone());
                }
                add_listed.push(lm);
            }
        }
        // 번들 확장 `grok-build`(`registerProvider`): 모델 정의는 항상 등록되고, 쓸 수 있으려면 자격이 있어야 한다. 끈 공급자는 뺀다.
        if !disabled.iter().any(|d| d == gjc_ai::grok_build::PROVIDER) && self.has_auth(gjc_ai::grok_build::PROVIDER) {
            // 확장 모델은 레지스트리 병합 뒤에 얹히는 런타임 모델이라(원본 `#runtimeModelOverlays`) 레지스트리를 겹치지 않는다.
            for mut lm in grok_build_models(&self.env) {
                if configured.contains(&(lm.provider.clone(), lm.id.clone())) {
                    continue;
                }
                if let Some(ov) = overrides.get(gjc_ai::grok_build::PROVIDER).and_then(|o| o.get(&lm.id.to_lowercase())).and_then(Value::as_object) {
                    configured_discovery::apply_override_to_listed(&mut lm, ov);
                }
                if let Some(m) = &lm.model {
                    add_models.push(m.clone());
                }
                add_listed.push(lm);
            }
        }
        self.models.extend(add_models);
        self.bundled_listing = add_listed;
    }

    /// `modelOverrides` 조회표(공급자 이름 소문자 → 모델 id 소문자 → 재정의). 원본 `normalizeModelOverrideKeys`(`model-registry.ts:1695`).
    /// 대소문자만 다른 공급자 키가 겹치면 BTreeMap 순서상 뒤의 것이 남는다(원본은 설정에 적힌 순서상 뒤가 이긴다).
    fn override_index(&self) -> HashMap<String, Map<String, Value>> {
        self.configured.iter().filter(|(_, s)| !s.model_overrides.is_empty()).map(|(k, s)| (k.to_lowercase(), s.model_overrides.clone())).collect()
    }

    /// 원본 `#applyModelOverrides`(`model-registry.ts:6482`): models.yml 정적 모델에 모델별 덮어쓰기를 적용한다.
    /// `#finalizeModels`의 thinking 단계(선언 thinking 복원 → enrich)는 `apply_override_to_model` 안에서 돌고,
    /// `declared`는 `#restoreDeclaredThinking`이 쓰는 정적 선언 thinking 원문이다. 번들·발견 모델은 `add_bundled`·
    /// `merge_discovered`·`host_listing`이 같은 함수로 따로 덮는다.
    fn apply_model_overrides(&mut self) {
        let overrides = self.override_index();
        if overrides.is_empty() {
            return;
        }
        for m in &mut self.models {
            let Some(ov) = overrides.get(&m.provider.to_lowercase()).and_then(|o| o.get(&m.id.to_lowercase())).and_then(Value::as_object) else { continue };
            let declared = self.static_specs.get(&(m.provider.clone(), m.id.clone())).and_then(|t| t.2.clone());
            configured_discovery::apply_override_to_model(m, ov, declared);
        }
    }

    /// 원본 `AuthStorage.hasAuth`(`auth-storage.ts:3964`)의 정적 부분: models.yml 키 → 저장 자격 → 환경변수.
    /// 런타임 키·OAuth 갱신·Vertex ADC·AWS 프로필은 보지 않는다.
    pub fn has_auth(&self, provider: &str) -> bool {
        if let Some(pa) = self.providers.get(provider)
            && (pa.api_key.as_ref().is_some_and(|k| resolve_config_value(k.expose(), &self.env).is_some())
                || pa.api_key_env.as_deref().is_some_and(|n| self.env.get(n).is_some()))
        {
            return true;
        }
        let storage = if provider == "openai-codex-device" { "openai-codex" } else { provider };
        if self.stored.iter().any(|c| c.provider == storage) {
            return true;
        }
        if provider_env_names(provider).iter().any(|n| self.env.get(n).is_some()) {
            return true;
        }
        (provider == "amazon-bedrock" && self.env.get("AWS_ACCESS_KEY_ID").is_some() && self.env.get("AWS_SECRET_ACCESS_KEY").is_some())
            || (provider == "google-vertex" && self.vertex_adc_key().is_some())
    }

    /// 원본 `serviceProviderMap["google-vertex"]`(`stream.ts:182`)의 ADC 갈래: 자격 파일·프로젝트·위치가 모두 있으면 `<authenticated>`.
    fn vertex_adc_key(&self) -> Option<String> {
        let credentials = match self.env.get("GOOGLE_APPLICATION_CREDENTIALS") {
            Some(path) => std::path::PathBuf::from(path),
            None => std::path::PathBuf::from(self.env.get("HOME")?).join(".config/gcloud/application_default_credentials.json"),
        };
        let has_project = self.env.get("GOOGLE_CLOUD_PROJECT").or_else(|| self.env.get("GCLOUD_PROJECT")).is_some();
        (credentials.exists() && has_project && self.env.get("GOOGLE_CLOUD_LOCATION").is_some()).then(|| "<authenticated>".to_string())
    }

    /// 암묵 로컬 provider(ollama·llama.cpp·lm-studio·omlx)를 두드려 모델을 더한다. `--list-models` 전용:
    /// 원본도 `refresh("online-if-uncached")`를 이 명령에서만 부른다(`main.ts` ~2240). models.yml에 설정됐거나 끈 provider는 건너뛴다.
    pub fn discover_local(&mut self) {
        let found = self.local_discovery()();
        self.add_discovered(found);
    }

    /// 원본 `refreshMissingQualifiedModelProviders`(`model-resolver.ts:89`): `<공급자>/<id>` 선택지의 공급자가 새로 고칠 수 있고
    /// 그 모델이 아직 없으면, 시작 모델을 고르기 전에 그 공급자 하나만 기다려 새로 고친다(`refreshProvider("online-if-uncached")`).
    /// 프로세스 안에 앞선 증거가 없으므로 전략은 늘 `online`이다. 공급자마다 한 번만 새로 고친다. 새로 고친 공급자가 있으면 참.
    pub fn refresh_missing_qualified(&mut self, selectors: &[String]) -> bool {
        let mut refreshed: Vec<String> = Vec::new();
        for selector in selectors {
            let Some(slash) = selector.find('/').filter(|&i| i > 0) else { continue };
            let provider_raw = &selector[..slash];
            let raw_id = &selector[slash + 1..];
            // `parseModelString`: 알맞은 `:<thinking>` 꼬리는 id에서 떼고 본다.
            let parsed_id = match raw_id.rsplit_once(':') {
                Some((head, level)) if is_thinking_suffix(level) => head,
                _ => raw_id,
            };
            let refreshable = self.refreshable_providers();
            let Some(provider) = refreshable.into_iter().find(|p| p.eq_ignore_ascii_case(provider_raw)) else { continue };
            if refreshed.contains(&provider) {
                continue;
            }
            let available = |id: &str| self.provider_authenticated(&provider) && self.models.iter().any(|m| m.provider.eq_ignore_ascii_case(&provider) && m.id.eq_ignore_ascii_case(id.trim()));
            if available(raw_id) || available(parsed_id) {
                continue;
            }
            self.refresh_provider(&provider);
            refreshed.push(provider);
        }
        !refreshed.is_empty()
    }

    /// 원본 `getRefreshableProviders`(`model-registry.ts:7345`) 중 옮긴 것: 발견 관리자 공급자(암묵 로컬·설정),
    /// 표준 공급자 설명자, 특수 공급자. 끈 공급자는 뺀다.
    fn refreshable_providers(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let names = self.implicit_inputs().into_iter().map(|i| i.provider).chain(self.configured.keys().cloned()).chain(CLOUD_DISCOVERY_ORDER.iter().map(|p| p.to_string()));
        for name in names {
            if !self.disabled.contains(&name) && !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    /// 공급자 하나를 기다려 새로 고치고 찾은 모델을 합친다(원본 `refreshProvider`).
    fn refresh_provider(&mut self, provider: &str) {
        let models_db = self.resolved_cache_db_path();
        let overrides = self.override_index();
        let implicit: Vec<ConfiguredInput> = self.implicit_inputs().into_iter().filter(|i| i.provider == provider).collect();
        let configured: Vec<ConfiguredInput> = self.configured_inputs().into_iter().filter(|i| i.provider == provider).collect();
        let cloud: Vec<_> = self.cloud_discovery_inputs().into_iter().filter(|d| d.provider == provider).collect();
        let mut found = configured_discovery::refresh_all(&models_db, &implicit);
        found.extend(refresh_cloud_providers(&models_db, cloud, &overrides));
        found.extend(configured_discovery::refresh_all(&models_db, &configured));
        self.add_discovered(found);
    }

    fn resolved_cache_db_path(&self) -> std::path::PathBuf {
        if !self.cache_db_path.as_os_str().is_empty() {
            self.cache_db_path.clone()
        } else {
            self.agent_db.with_file_name("models.db")
        }
    }

    /// 암묵 로컬 provider 찾기를 다른 스레드에서 돌릴 수 있게 떼어 낸다(원본 `refreshInBackground("online-if-uncached")`:
    /// 세션을 열 때 기다리지 않고 찾는다, `sdk/session.ts:767`). 돌려받은 결과는 [`ModelRegistry::add_discovered`]로 더한다.
    pub fn local_discovery(&self) -> impl FnOnce() -> Vec<ListedModel> + Send + 'static {
        let cloud = self.cloud_discovery_inputs();
        let configured = self.configured_inputs();
        let implicit = self.implicit_inputs();
        let models_db = self.resolved_cache_db_path();
        let overrides = self.override_index();
        move || {
            // 원본 `#discoverProviderModels`: 암묵·설정 공급자 모두 같은 새로 고침(`online-if-uncached` + 행 쓰기)을 돈다.
            // 원본은 설정 공급자 묶음과 내장 공급자 묶음을 `Promise.all`로 함께 돌린다. 차례로 돌면 앞 묶음의 루프백 조회가 끝나기 전에
            // 인쇄 모드가 끝나 설정 공급자의 `/v1/models`가 나가지 않는다.
            let (found_implicit, found_cloud, found_configured) = std::thread::scope(|s| {
                let implicit = s.spawn(|| configured_discovery::refresh_all(&models_db, &implicit));
                let cloud = s.spawn(|| refresh_cloud_providers(&models_db, cloud, &overrides));
                let configured = s.spawn(|| configured_discovery::refresh_all(&models_db, &configured));
                (implicit.join().unwrap_or_default(), cloud.join().unwrap_or_default(), configured.join().unwrap_or_default())
            });
            let mut found = found_implicit;
            found.extend(found_cloud);
            found.extend(found_configured);
            found
        }
    }

    /// 직전 발견의 공급자 증거를 기록한다(오프라인 재적재 시 회전 계정 캐시 재사용용, `e913626aac`).
    pub fn record_discovery_evidence(&mut self, provider: &str, api_key: Option<String>, auth_generation: String, endpoint: String) {
        if let Some(key) = api_key {
            self.provider_evidence_api_keys.insert(provider.to_string(), key);
        } else {
            self.provider_evidence_api_keys.remove(provider);
        }
        self.descriptor_discovery_evidence.insert(provider.to_string(), (auth_generation, endpoint));
    }

    /// 원본 `#offlineDiscoveryEvidenceKey`(`e913626aac`·`fb6c5c27f3`·`a9f72cb49e`·`0708237f80`):
    /// 오프라인 새로 고침에서는 설정 키·핀이 없는 공급자에 한해 직전 게시 증거의 저장 키가 여전히 유효하고
    /// 증거 세대가 일치할 때만 그 키를 재사용한다(회전 계정 캐시 드롭 방지).
    pub fn offline_discovery_evidence_key(&self, provider: &str) -> Option<String> {
        if self.config_api_key(provider).is_some() {
            return None;
        }
        let storage = if provider == "openai-codex-device" { "openai-codex" } else { provider };
        let has_pin = crate::auth_store::pins()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(storage);
        if has_pin {
            return None;
        }
        let (recorded_gen, _) = self.descriptor_discovery_evidence.get(provider)?;
        let api_key = self.provider_evidence_api_keys.get(provider)?;
        let still_stored = self
            .stored
            .iter()
            .filter(|c| c.provider == provider)
            .any(|row| self.stored_row_key(row).as_deref() == Some(api_key.as_str()));
        if !still_stored {
            return None;
        }
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
        let rows: Vec<(i64, &str, Value)> = self
            .stored
            .iter()
            .filter(|c| c.provider == provider)
            .map(|c| (c.id, c.kind.as_str(), serde_json::from_str::<Value>(&c.data).unwrap_or(Value::Null)))
            .collect();
        let env_key = provider_env_names(provider).iter().find_map(|n| self.env.get(n));
        let current_gen = crate::model_manager::stored_auth_evidence(provider, &rows, api_key, &|name| self.env.get(name), env_key, now_ms)?;
        if &current_gen == recorded_gen {
            Some(api_key.clone())
        } else {
            None
        }
    }

    /// 오프라인 새로 고침: 네트워크 없이 출처가 맞는 캐시만 반영한다(회전 계정 증거 재사용 + 루프백 vLLM/SGLang·Rapid-MLX 바인딩 캐시 강제).
    pub fn refresh_offline(&mut self) {
        use crate::model_manager::{ModelsDev, ReqwestHttp, Strategy, descriptor_provenance_for, discover_provider, local_identity_guard_version, normalize_discovery_evidence_endpoint};
        let models_db = self.resolved_cache_db_path();
        if models_db.as_os_str().is_empty() {
            return;
        }
        let overrides = self.override_index();
        let http: std::sync::Arc<dyn crate::model_manager::Http> = std::sync::Arc::new(ReqwestHttp);
        let mut found = Vec::new();
        for input in self.implicit_inputs().into_iter().chain(self.configured_inputs()) {
            found.extend(configured_discovery::refresh_with_strategy(http.clone(), &models_db, &input, Strategy::Offline));
        }
        let dev = ModelsDev::global();
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        for d in self.cloud_discovery_inputs_for_strategy(Strategy::Offline) {
            let endpoint = normalize_discovery_evidence_endpoint(d.base_url.as_deref().unwrap_or_default());
            let expected = d.auth_evidence.as_deref().and_then(|e| descriptor_provenance_for(&d.provider, e, &endpoint, d.project_id.as_deref()));
            if local_identity_guard_version(&d.provider, &endpoint).is_some() {
                let bound = expected.as_deref().is_some_and(|exp| {
                    crate::model_cache::read_model_cache(&d.provider, 24 * 60 * 60 * 1000, now_ms, &models_db, None)
                        .is_some_and(|c| c.dynamic_model_ids.is_some() && c.dynamic_model_provenance.as_deref() == Some(exp))
                });
                if !bound {
                    continue;
                }
            }
            let models = discover_provider(http.clone(), dev, &models_db, &d, Strategy::Offline).unwrap_or_default();
            found.extend(convert_cloud_models(&d.provider, models, &overrides));
        }
        self.add_discovered(found);
    }

    /// 암묵 로컬 공급자 5종(ollama·llama.cpp·lm-studio·omlx·rapid-mlx)의 디스커버리 입력. 원본 `#addImplicitDiscoverableProviders`:
    /// models.yml에 있거나 끈 공급자는 건너뛰고, `agent.db` 경로가 없는 레지스트리(시험·임베딩)도 건너뛴다.
    fn implicit_inputs(&self) -> Vec<ConfiguredInput> {
        const SPECS: [(&str, &str, &str); 5] = [
            ("ollama", "OLLAMA_BASE_URL", "http://127.0.0.1:11434"),
            ("llama.cpp", "LLAMA_CPP_BASE_URL", "http://127.0.0.1:8080"),
            ("lm-studio", "LM_STUDIO_BASE_URL", "http://127.0.0.1:1234/v1"),
            ("omlx", "OMLX_BASE_URL", "http://127.0.0.1:8080/v1"),
            ("rapid-mlx", "RAPID_MLX_BASE_URL", "http://localhost:8000/v1"),
        ];
        if self.agent_db.as_os_str().is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (provider, env_name, default) in SPECS {
            if self.disabled.iter().any(|d| d == provider) || self.providers.contains_key(provider) {
                continue;
            }
            let resolved = if matches!(provider, "omlx" | "rapid-mlx") {
                // 원본 `resolveProviderBaseUrlFromEnv`·`#addImplicitDiscoverableProviders` 모두 루프백만 믿는다.
                crate::discovery::loopback_base_url(self.env.get(env_name), default)
            } else {
                self.env.get(env_name).unwrap_or_else(|| default.to_string())
            };
            // 원본 `#isCredentiallessProvider`: 저장·환경 자격이 하나라도 있으면 자격이 필요한 공급자다.
            // 그 세대 증거는 재현하지 않으므로 `implicit_input`이 재사용 불가 출처를 만든다.
            let credentialless = !self.has_auth(provider);
            let api_key = self.provider_api_key(provider, false, None, None);
            out.extend(configured_discovery::implicit_input(provider, &resolved, api_key, credentialless));
        }
        out
    }

    /// models.yml 공급자의 디스커버리 입력(원본 `discoverableProviders`). `agent.db` 경로가 없는 레지스트리(시험·임베딩)와 끈 공급자는 건너뛴다.
    fn configured_inputs(&self) -> Vec<ConfiguredInput> {
        if self.agent_db.as_os_str().is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (provider, spec) in &self.configured {
            if self.disabled.iter().any(|d| d == provider) {
                continue;
            }
            let pa = self.providers.get(provider);
            let yml_key = pa.and_then(|pa| {
                pa.api_key
                    .as_ref()
                    .filter(|k| !k.expose().starts_with('!'))
                    .and_then(|k| resolve_config_value(k.expose(), &self.env))
                    .or_else(|| pa.api_key_env.as_deref().and_then(|n| self.env.get(n)))
            });
            let env = InputEnv {
                api_key: self.provider_api_key(provider, false, None, None),
                keyless: pa.is_some_and(|p| p.auth_none),
                has_stored_credential: self.stored.iter().any(|c| c.provider == *provider),
                yml_key,
                fallback_base_url: self.provider_base_url_for_discovery(provider),
                resolved_headers: resolve_headers(&[spec.headers.as_slice()], &self.env),
            };
            out.extend(configured_discovery::build_input(provider, spec, env));
        }
        out
    }

    /// 원본 `#loadCachedDiscoverableModels`: 출처가 맞는 `models.db` 행의 모델을 신선도와 무관하게 레지스트리에 더한다.
    /// 설정 공급자에 이어 암묵 로컬 공급자 순이다(원본 `discoveryManager.providers`의 등록 순서).
    /// 원본 `#loadCachedStandardProviderModels`(`model-registry.ts:3797`): 레지스트리를 만들 때 표준 공급자(`PROVIDER_DESCRIPTORS`)의
    /// 캐시 행을 출처가 맞으면 (오래됐어도) 바로 싣는다. 이때 원본의 증거 세대는 엿본 키 없이 계산되므로(`#providerEvidenceApiKeys`가 비어 있다)
    /// 키 지문이 비는 저장 자격(OAuth·저장 키)의 행은 맞지 않고, 저장 자격 없이 환경 키로 찾은 행만 맞는다(실측 groq).
    /// 특수 공급자(openai-codex)와 발견을 설정한 models.yml 공급자는 건너뛴다.
    fn load_cached_standard(&mut self) {
        use crate::model_manager::{credentialless_evidence, descriptor_provenance_for, env_auth_evidence, normalize_discovery_evidence_endpoint};
        if self.agent_db.as_os_str().is_empty() {
            return;
        }
        let models_db = self.resolved_cache_db_path();
        let overrides = self.override_index();
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        for provider in CLOUD_DISCOVERY_ORDER {
            if provider == "openai-codex" || self.configured.contains_key(provider) || self.stored.iter().any(|c| c.provider == provider) {
                continue;
            }
            let evidence = if let Some(key) = provider_env_names(provider).iter().find_map(|n| self.env.get(n)).filter(|k| !k.is_empty()) {
                env_auth_evidence(&key)
            } else if self.keyless_providers.contains(provider) && !self.has_auth(provider) {
                credentialless_evidence(provider)
            } else {
                continue;
            };
            let endpoint = normalize_discovery_evidence_endpoint(&self.provider_base_url_for_discovery(provider).unwrap_or_default());
            let Some(expected) = descriptor_provenance_for(provider, &evidence, &endpoint, None) else { continue };
            let Some(cache) = crate::model_cache::read_model_cache(provider, 24 * 60 * 60 * 1000, now_ms, &models_db, None) else { continue };
            if cache.dynamic_model_ids.is_none() || cache.dynamic_model_provenance.as_deref() != Some(expected.as_str()) {
                continue;
            }
            let models = cache.models.into_iter().filter_map(|m| match m {
                Value::Object(o) => Some(o),
                _ => None,
            });
            let mut found = convert_cloud_models(provider, models, &overrides);
            // 원본은 캐시 모델에도 공급자 전송 재정의(`#resolveProviderOverride`)를 입힌다.
            if let Some(t) = self.provider_transport(provider) {
                found.iter_mut().for_each(|lm| apply_transport_and_enrich(lm, &t));
            }
            self.merge_discovered(found, false);
        }
    }

    fn load_cached_configured(&mut self) {
        let inputs = self.configured_inputs();
        let implicit = self.implicit_inputs();
        if inputs.is_empty() && implicit.is_empty() {
            return;
        }
        let models_db = self.resolved_cache_db_path();
        for input in inputs.iter().chain(&implicit) {
            let found = configured_discovery::cached_models(input, &models_db);
            self.merge_discovered(found, false);
        }
    }

    /// 자격이 있는 공급자의 새로 고침 입력(원본 `#collectBuiltInModelManagerOptions`의 표준 공급자 갈래).
    /// models.yml에 적힌·끈 공급자와 `agent.db` 경로가 없는 레지스트리(시험·임베딩)는 건너뛴다.
    fn cloud_discovery_inputs(&self) -> Vec<crate::model_manager::ProviderDiscovery> {
        self.cloud_discovery_inputs_for_strategy(crate::model_manager::Strategy::Online)
    }

    fn cloud_discovery_inputs_for_strategy(&self, strategy: crate::model_manager::Strategy) -> Vec<crate::model_manager::ProviderDiscovery> {
        use crate::model_manager::{ProviderDiscovery, Strategy, env_auth_evidence, is_refresh_provider, stored_auth_evidence};
        if self.agent_db.as_os_str().is_empty() {
            return Vec::new();
        }
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
        // 원본 `#discoverBuiltInProviderModels`: 설정 발견(`discoveryManager.providers`: models.yml 발견·암묵 로컬)이 맡은 공급자와
        // models.yml에 적은 vllm·sglang은 건너뛴다. 주소·키만 바꾼 models.yml 재정의는 내장 설명자로 그대로 찾는다.
        let configured_discovery: Vec<String> = self.configured_inputs().into_iter().chain(self.implicit_inputs()).map(|i| i.provider).collect();
        let mut out = Vec::new();
        for provider in CLOUD_DISCOVERY_ORDER {
            if !is_refresh_provider(provider)
                || self.disabled.iter().any(|d| d == provider)
                || configured_discovery.iter().any(|p| p == provider)
                || (matches!(provider, "vllm" | "sglang") && self.providers.contains_key(provider))
            {
                continue;
            }
            let keyless = self.keyless_providers.contains(provider);
            let base_url = self.provider_base_url_for_discovery(provider);
            let api_key = if strategy == Strategy::Offline {
                self.offline_discovery_evidence_key(provider)
                    .or_else(|| self.provider_api_key(provider, false, None, None))
            } else {
                self.provider_api_key(provider, false, None, None)
            }
            .filter(|k| !k.is_empty());
            // 원본 `#collectBuiltInModelManagerOptions`: vllm의 로컬 토큰은 자격이 아니고, vllm·sglang은 주소가 없거나 루프백일 때만 자격 없이 찾는다.
            let authenticated = api_key.as_deref().is_some_and(|k| !(provider == "vllm" && k == "vllm-local"));
            let keyless_allowed = keyless
                && (!matches!(provider, "vllm" | "sglang") || base_url.as_deref().is_none_or(|b| crate::discovery::loopback_base_url(Some(b.to_string()), "") == b));
            if !authenticated && !keyless_allowed {
                continue;
            }
            let api_key = api_key.unwrap_or_default();
            if keyless && !self.has_auth(provider) {
                let auth_evidence = Some(crate::model_manager::credentialless_evidence(provider));
                out.push(ProviderDiscovery { provider: provider.to_string(), api_key, base_url, auth_evidence, account_id: None, project_id: None, fetch_endpoint: None });
                continue;
            }
            let rows: Vec<(i64, &str, Value)> = self
                .stored
                .iter()
                .filter(|c| c.provider == provider)
                .map(|c| (c.id, c.kind.as_str(), serde_json::from_str::<Value>(&c.data).unwrap_or(Value::Null)))
                .collect();
            let env_key = provider_env_names(provider).iter().find_map(|n| self.env.get(n));
            let auth_evidence = if rows.is_empty() {
                env_key.map(|k| env_auth_evidence(&k))
            } else {
                stored_auth_evidence(provider, &rows, &api_key, &|name| self.env.get(name), env_key, now_ms)
            };
            // 원본 `resolveOAuthAccountIdForAccessToken`: 엿본 토큰과 같은 OAuth 행의 계정, 없으면 OAuth 행이 하나일 때 그 계정.
            let account_id = (provider == "openai-codex")
                .then(|| {
                    let oauth: Vec<&Value> = rows.iter().filter(|(_, kind, _)| *kind == "oauth").map(|(_, _, c)| c).collect();
                    let account = |c: &Value| c.get("accountId").and_then(Value::as_str).map(str::to_string);
                    match oauth.iter().find(|c| c.get("access").and_then(Value::as_str) == Some(api_key.as_str())) {
                        Some(c) => account(c),
                        None if oauth.len() == 1 => account(oauth[0]),
                        None => None,
                    }
                })
                .flatten();
            out.push(ProviderDiscovery { provider: provider.to_string(), api_key, base_url, auth_evidence, account_id, project_id: None, fetch_endpoint: None });
        }
        out
    }

    /// 원본 `#getProviderBaseUrlForDiscovery`(`model-registry.ts:6215`): yml 공급자 재정의 → 환경 → 번들 모델의 첫 주소.
    fn provider_base_url_for_discovery(&self, provider: &str) -> Option<String> {
        self.provider_overrides
            .get(provider)
            .and_then(|o| o.base_url.clone())
            .or_else(|| self.provider_base_url_from_env(provider))
            .or_else(|| {
                catalog::bundled_raw(provider).iter().find_map(|(_, v)| v.get("baseUrl").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string))
            })
    }

    /// 원본 `resolveProviderBaseUrlFromEnv`(`model-registry.ts:1182`): `PROVIDER_BASE_URL_ENV_ALIASES` + 일반
    /// `<NAME>_BASE_URL`(공백 아닌 문자는 `_`). `omlx`·`rapid-mlx`는 루프백만 믿는다.
    fn provider_base_url_from_env(&self, provider: &str) -> Option<String> {
        let value = provider_base_url_env_keys(provider).iter().find_map(|k| self.env.get(k))?;
        match provider {
            "omlx" => Some(crate::discovery::loopback_base_url(Some(value), "http://127.0.0.1:8080/v1")),
            "rapid-mlx" => Some(crate::discovery::loopback_base_url(Some(value), "http://localhost:8000/v1")),
            _ => Some(value),
        }
    }

    /// 원본 `ModelRegistry.getProviderBaseUrl`(`model-registry.ts:7375`): 공급자 모델의 첫 `baseUrl`, 없으면 환경 주소.
    /// 이 구현이 전송하지 못하는 API의 번들 모델(google-gemini-cli·google-antigravity 등)도 원본 모델 목록에는 있으므로,
    /// 그 공급자는 재정의 주소, 없으면 첫 번들 모델 주소를 쓴다.
    pub fn provider_base_url(&self, provider: &str) -> Option<String> {
        self.models
            .iter()
            .find(|m| m.provider == provider && !m.base_url.is_empty())
            .map(|m| m.base_url.clone())
            .or_else(|| {
                let raw = crate::catalog::bundled_raw(provider);
                let (_, first) = raw.first()?;
                self.resolved_provider_override(provider)
                    .and_then(|o| o.base_url)
                    .or_else(|| first.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                    .filter(|b| !b.is_empty())
            })
            .or_else(|| self.provider_base_url_from_env(provider))
    }

    /// 공급자 재정의에서 모델에 입힐 전송 부분(헤더는 환경으로 풀어 둔다).
    fn provider_transport(&self, provider: &str) -> Option<Transport> {
        self.resolved_provider_override(provider)
            .map(|o| (o.base_url, resolve_headers(&[o.headers.as_slice()], &self.env), o.compat, o.cache_retention, o.stream_idle_timeout_ms, o.request_transform))
    }

    /// 원본 `#resolveProviderOverride`(`model-registry.ts:6197`): yml `baseUrl`이 우선, 없으면 환경 주소를
    /// 얹은 재정의, 둘 다 없으면 yml 재정의 그대로(헤더·compat만 바꾸는 경우)다.
    fn resolved_provider_override(&self, provider: &str) -> Option<ProviderOverride> {
        let explicit = self.provider_overrides.get(provider);
        if explicit.is_some_and(|o| o.base_url.is_some()) {
            return explicit.cloned();
        }
        let env_base = self.provider_base_url_from_env(provider);
        match (explicit, env_base) {
            (Some(o), b) => Some(ProviderOverride { base_url: b, ..o.clone() }),
            (None, Some(b)) => Some(ProviderOverride { base_url: Some(b), ..ProviderOverride::default() }),
            (None, None) => None,
        }
    }

    /// 찾은 모델을 더한다. 로컬 공급자 모델은 이미 있는 provider/id를 건너뛰고(두 번 찾아도 한 번만 든다),
    /// 모델 관리자가 새로 고친 공급자(`model_manager::is_refresh_provider`)의 모델은 같은 provider/id를 제자리에서 바꾼다
    /// (원본 `#mergeResolvedModels`: 컨텍스트·출력 한도가 `UNK_*`이면 기존 값을 유지).
    pub fn add_discovered(&mut self, found: Vec<ListedModel>) {
        self.merge_discovered(found, true);
    }

    /// [`ModelRegistry::add_discovered`]의 본체. `keep_unknown_limits`는 발견한 한도가 `UNK_*`면 기존 값을 유지할지다
    /// (새로 고침은 기존 모델이 기반이라 유지하고, 캐시 적재는 정적 모델이 아직 합쳐지기 전이라 유지하지 않는다, `model-registry.ts:3512~3530`).
    /// models.yml 정적 모델과 같은 provider/id면 정적이 직접 적은 필드가 이긴다(`#mergeCustomModels`).
    fn merge_discovered(&mut self, found: Vec<ListedModel>, keep_unknown_limits: bool) {
        let overrides = self.override_index();
        // #7971 (`8e1e7067da`): O(N) 인덱스 맵으로 병합 시 선형 탐색 제거.
        let mut yml_index: HashMap<(String, String), usize> = HashMap::with_capacity(self.yml_count);
        for (i, m) in self.models.iter().take(self.yml_count).enumerate() {
            yml_index.entry((m.provider.clone(), m.id.clone())).or_insert(i);
        }
        let mut tail_model_index: HashMap<(String, String), usize> = HashMap::with_capacity(self.models.len().saturating_sub(self.yml_count));
        for (offset, m) in self.models.iter().skip(self.yml_count).enumerate() {
            tail_model_index.entry((m.provider.clone(), m.id.clone())).or_insert(self.yml_count + offset);
        }
        let mut bundled_index: HashMap<(String, String), usize> = HashMap::with_capacity(self.bundled_listing.len());
        for (i, l) in self.bundled_listing.iter().enumerate() {
            bundled_index.entry((l.provider.clone(), l.id.clone())).or_insert(i);
        }
        let mut discovered_keys: std::collections::HashSet<(String, String)> =
            self.discovered.iter().map(|d| (d.provider.clone(), d.id.clone())).collect();
        for mut lm in found {
            let key = (lm.provider.clone(), lm.id.clone());
            let configured = self.configured.contains_key(&lm.provider);
            if configured
                && let Some((stat, spec, declared)) = self.static_specs.get(&key).cloned()
                && let Some(&slot) = yml_index.get(&key)
                && let Some(mut repl) = lm.model.clone()
            {
                if keep_unknown_limits {
                    configured_discovery::keep_known_limits(&mut repl, &self.models[slot]);
                }
                self.models[slot] = configured_discovery::overlay_static(&repl, &stat, &spec);
                // 원본 `#resolveDiscoveredModelCatalog`: 정적과 합친 뒤 `#applyModelOverrides`가 다시 돈다.
                if let Some(ov) = overrides.get(&lm.provider.to_lowercase()).and_then(|o| o.get(&lm.id.to_lowercase())).and_then(Value::as_object).cloned() {
                    configured_discovery::apply_override_to_model(&mut self.models[slot], &ov, declared);
                }
                // 원본 `#mergeCustomModels`는 정적 모델을 발견 목록의 그 자리에 바꿔 넣는다. 전체 목록 차례(`host_listing`)를 위해 자리만 남긴다.
                if discovered_keys.insert(key) {
                    self.discovered.push(ListedModel::from_model(&self.models[slot]));
                }
                continue;
            }
            let refreshed = configured || crate::model_manager::is_refresh_provider(&lm.provider);
            let pos = bundled_index.get(&key).copied();
            // 원본 `mergeDiscoveredModel`(`#resolveDiscoveredModelCatalog`): 발견 모델의 요청 주소는 공급자 재정의 주소가 이기고,
            // 재정의 헤더는 같은 모델이 아직 없을 때만 더한다. 그 뒤 `#finalizeModels`가 바뀐 주소로 thinking을 다시 판정한다.
            if refreshed
                && !configured
                && let Some((base, headers, _, _, idle, rt)) = self.provider_transport(&lm.provider)
            {
                let headers = if pos.is_some() { BTreeMap::new() } else { headers };
                configured_discovery::apply_provider_transport(&mut lm, base.as_deref(), &headers, None);
                // 원본 `mergeDiscoveredModel`: 유휴 시간은 모델 값 ?? 재정의 값(openai 두 api만), `requestTransform`은 재정의를 합친다.
                configured_discovery::apply_provider_retention_idle(&mut lm, None, idle, rt.as_ref());
                enrich_thinking(&mut lm);
            }
            match (pos, refreshed) {
                (Some(_), false) => continue,
                (Some(i), true) => {
                    let (ctx, out) = (self.bundled_listing[i].context_window, self.bundled_listing[i].max_tokens);
                    if lm.context_window == crate::model_manager::UNK_CONTEXT_WINDOW as u64 {
                        lm.context_window = ctx;
                    }
                    if lm.max_tokens == crate::model_manager::UNK_MAX_TOKENS as u64 {
                        lm.max_tokens = out;
                    }
                    if let Some(m) = &mut lm.model {
                        m.context_window = lm.context_window;
                        m.max_tokens = lm.max_tokens;
                    }
                    if let Some(m) = &lm.model
                        && let Some(&slot) = tail_model_index.get(&key)
                    {
                        self.models[slot] = m.clone();
                    }
                    self.bundled_listing[i] = lm;
                }
                (None, _) => {
                    if let Some(m) = &lm.model {
                        tail_model_index.entry(key.clone()).or_insert(self.models.len());
                        self.models.push(m.clone());
                    }
                    discovered_keys.insert(key.clone());
                    self.discovered.push(lm.clone());
                    bundled_index.entry(key).or_insert(self.bundled_listing.len());
                    self.bundled_listing.push(lm);
                }
            }
        }
    }

    /// 현재 카탈로그 스냅샷을 한 번만 만들어 여러 선택자 해석에 재사용한다(`8e1e7067da`).
    pub fn catalog_snapshot(&self) -> Vec<ListedModel> {
        self.host_listing()
    }

    /// 스냅샷에서 `(provider, id)`로 모델을 찾는다(`8e1e7067da`).
    pub fn resolve_in_catalog<'a>(&self, catalog: &'a [ListedModel], provider: &str, id: &str) -> Option<&'a ListedModel> {
        catalog.iter().find(|m| m.provider == provider && m.id == id)
    }

    /// 목록 표시용 전체: 해석 가능한 모델 + 전송 API가 3종 밖인 가용 모델.
    pub fn listing(&self) -> Vec<ListedModel> {
        self.models.iter().take(self.yml_count).map(ListedModel::from_model).chain(self.bundled_listing.iter().cloned()).collect()
    }

    /// 원본 `#catalogModelOrder`: 레지스트리 전체 목록([`Self::host_listing`] 차례)에서 선택자(`provider/id`)가 처음 나온 자리.
    pub fn catalog_order(&self) -> HashMap<String, usize> {
        let mut order = HashMap::new();
        for (i, m) in self.host_listing().iter().enumerate() {
            order.entry(format!("{}/{}", m.provider, m.id)).or_insert(i);
        }
        order
    }

    /// 호스트 `models.list`용 전체: 원본 호스트는 `getAll()`(가용 여부와 무관, 끈 provider 제외 안 함)을 싣는다(`session-runtime.ts:2636`).
    /// 차례는 원본 `#models`(`model-registry.ts:3512~3532`)와 같다: 번들 카탈로그(provider 이름순) → 발견한 로컬 모델(캐시·디스커버리)
    /// → models.yml의 새 모델. 번들과 provider/id가 같은 models.yml 모델은 그 자리를 바꿔치고(`#mergeCustomModels`, 3744) 새 모델은
    /// 뒤에 붙는다. 확장이 `registerProvider`로 더한 모델이 맨 끝이다(`meta-orig.txt`의 `auth.providers`).
    pub fn host_listing(&self) -> Vec<ListedModel> {
        let yml: Vec<ListedModel> = self.models.iter().take(self.yml_count).map(ListedModel::from_model).collect();
        let unsupported: std::collections::HashSet<(&str, &str)> = self.unsupported.iter().map(|m| (m.provider.as_str(), m.id.as_str())).collect();
        let overrides = self.override_index();
        let bundled_providers: std::collections::HashSet<&'static str> = catalog::bundled_providers().collect();
        let transport = |mut lm: ListedModel| {
            // 원본 `#loadBuiltInModels`(`model-registry.ts:3605`): 공급자 재정의는 번들 카탈로그의 모델에만 걸린다.
            if bundled_providers.contains(lm.provider.as_str())
                && let Some(o) = self.resolved_provider_override(&lm.provider)
            {
                let headers = resolve_headers(&[o.headers.as_slice()], &self.env);
                configured_discovery::apply_provider_transport(&mut lm, o.base_url.as_deref(), &headers, o.compat.as_ref());
                // 원본 `#applyProviderTransportOverride`: 캐시 보존·유휴 감시 시간·`requestTransform`도 번들 모델에 얹는다.
                configured_discovery::apply_provider_retention_idle(&mut lm, o.cache_retention, o.stream_idle_timeout_ms, o.request_transform.as_ref());
            }
            lm
        };
        let model_override = |mut lm: ListedModel| {
            if let Some(ov) = overrides.get(&lm.provider.to_lowercase()).and_then(|o| o.get(&lm.id.to_lowercase())).and_then(Value::as_object) {
                configured_discovery::apply_override_to_listed(&mut lm, ov);
            }
            lm
        };
        let mut all: Vec<ListedModel> = catalog::bundled().iter().filter(|m| !unsupported.contains(&(m.provider.as_str(), m.id.as_str()))).cloned().map(transport).collect();
        // 원본 `#mergeRegistryModelMetadata`(`model-registry.ts:3521`): 번들(과 캐시) 위에 수락된 레지스트리 프리셋을 겹친다.
        // 같은 provider/id는 제자리에서 바뀌고, 새 모델은 목록 끝에 붙는다. 모델별 덮어쓰기는 그 뒤다.
        let presets: Vec<&Value> = self.registry.presets.iter().collect();
        let bundled_count = all.len();
        merge_registry_models(&mut all, &presets);
        let registry_new = all.split_off(bundled_count);
        let mut all: Vec<ListedModel> = all.into_iter().map(model_override).collect();
        // 세션을 연 뒤 찾은 로컬 모델(원본 `getAll()`에는 발견한 모델도 든다). 원본에서 캐시된 발견 모델은 레지스트리 새 모델보다 앞이다.
        all.extend(self.discovered.iter().cloned());
        all.extend(registry_new.into_iter().map(model_override));
        // models.yml 모델은 번들·발견·레지스트리 모델과 provider/id가 같으면 그 자리를 바꿔치고(`#mergeCustomModels`), 아니면 뒤에 붙는다.
        let mut index: HashMap<(String, String), usize> = HashMap::new();
        for (i, m) in all.iter().enumerate() {
            index.entry((m.provider.clone(), m.id.clone())).or_insert(i);
        }
        let mut added = Vec::new();
        for m in yml {
            match index.get(&(m.provider.clone(), m.id.clone())) {
                Some(&i) => all[i] = m,
                None => added.push(m),
            }
        }
        all.extend(added);
        let taken: std::collections::HashSet<(String, String)> = all.iter().map(|m| (m.provider.clone(), m.id.clone())).collect();
        all.extend(grok_build_models(&self.env).into_iter().filter(|m| !taken.contains(&(m.provider.clone(), m.id.clone()))).map(transport).map(model_override));
        all
    }

    /// 원본 `modelRegistry.getAll()`의 전체 목록 차례(`autoroutingProviderOrder`·카탈로그 지문의 입력):
    /// [`host_listing`]과 같되 세션 뒤 비동기 발견(`discovered`) 모델을 맨 뒤에 둔다
    /// (원본은 발견이 끝나는 대로 `#mergeCustomModels`로 카탈로그 끝에 붙는다).
    pub fn autorouting_listing(&self) -> Vec<ListedModel> {
        let all = self.host_listing();
        if self.discovered.is_empty() {
            return all;
        }
        let found: std::collections::HashSet<(String, String)> = self.discovered.iter().map(|m| (m.provider.clone(), m.id.clone())).collect();
        let (mut head, mut tail) = (Vec::with_capacity(all.len()), Vec::new());
        for m in all {
            if found.contains(&(m.provider.clone(), m.id.clone())) { tail.push(m) } else { head.push(m) }
        }
        head.extend(tail);
        head
    }

    /// models.yml이 정의한 모델인가(번들 카탈로그 항목이 아니라).
    pub fn is_configured(&self, provider: &str, id: &str) -> bool {
        self.models.iter().take(self.yml_count).any(|m| m.provider == provider && m.id == id)
    }

    /// 원본 `ProviderSelectionPolicy.rank`(`provider-selection-policy.ts:85`): 명시 순서 인덱스, 빠진 OAuth provider는 `n`, 나머지는 `n+1`.
    /// OAuth 판정은 저장 자격에 `oauth`만 있고 `api_key`가 없을 때(`getEffectiveCredentialType`의 정적 근사).
    pub fn provider_rank(&self, provider: &str) -> usize {
        let p = provider.trim().to_lowercase();
        if let Some(i) = self.provider_order.iter().position(|x| *x == p) {
            return i;
        }
        let creds = || self.stored.iter().filter(|c| c.provider.to_lowercase() == p);
        let oauth = creds().any(|c| c.kind == "oauth") && !creds().any(|c| c.kind == "api_key");
        self.provider_order.len() + usize::from(!oauth)
    }

    /// 원본 `ModelRegistry.automaticProviderOrder`(`model-registry.ts:6810`): 명시한 `modelProviderOrder`가 앞, 그 뒤는 카탈로그 첫 등장 순서이고,
    /// 순위(명시 인덱스 < 빠진 OAuth < 나머지)로 안정 정렬한다. 소문자 공급자 id를 돌려준다.
    pub fn automatic_provider_order(&self) -> Vec<String> {
        let mut catalog: Vec<String> = Vec::new();
        for m in &self.models {
            let p = m.provider.trim().to_lowercase();
            if !p.is_empty() && !catalog.contains(&p) {
                catalog.push(p);
            }
        }
        let mut ordered = self.provider_order.clone();
        for p in &catalog {
            if !ordered.contains(p) {
                ordered.push(p.clone());
            }
        }
        ordered.sort_by_key(|p| (self.provider_rank(p), catalog.iter().position(|c| c == p).unwrap_or(usize::MAX)));
        ordered
    }

    /// 원본 `getAvailable()`의 정적 부분(`#isModelAvailable`): 끈 공급자가 아니고 자격이 풀리거나 자격이 필요 없는 공급자의 모델(등록 순서).
    pub fn available_models(&self) -> Vec<&Model> {
        self.models.iter().filter(|m| !self.disabled.contains(&m.provider) && (self.provider_authenticated(&m.provider) || self.api_key(m).is_some())).collect()
    }

    /// YAML 본문으로 만든다.
    pub fn from_yaml(text: &str, env: CredentialEnv) -> Result<ModelRegistry, String> {
        let parsed = parse_models_yml(text, &env)?;
        let mut registry = ModelRegistry {
            yml_count: parsed.models.len(),
            models: parsed.models,
            unsupported: parsed.unsupported,
            model_bindings: parsed.model_bindings,
            profiles: parsed.profiles,
            equivalence: parsed.equivalence,
            providers: parsed.providers,
            env,
            bundled_listing: Vec::new(), discovered: Vec::new(),
            disabled: Vec::new(),
            provider_order: Vec::new(),
            stored: Vec::new(),
            agent_db: std::path::PathBuf::new(),
            models_path: std::path::PathBuf::new(),
            cache_db_path: std::path::PathBuf::new(),
            keyless_providers: std::collections::HashSet::new(),
            provider_evidence_api_keys: HashMap::new(),
            descriptor_discovery_evidence: HashMap::new(),
            configured: parsed.configured,
            provider_overrides: parsed.provider_overrides,
            static_specs: parsed.static_specs,
            registry: Default::default(),
            models_error: None,
        };
        registry.register_credentialless_descriptor_providers();
        // 원본 `#applyModelOverrides` + `#finalizeModels`(`model-registry.ts:3531~3532`): 정적 모델에도 덮어쓴다.
        registry.apply_model_overrides();
        Ok(registry)
    }

    /// 이미 만든 모델 목록으로 만든다(프로바이더 인증 설정 없음).
    pub fn from_models(models: Vec<Model>, env: CredentialEnv) -> ModelRegistry {
        let mut registry = ModelRegistry {
            yml_count: models.len(),
            models,
            unsupported: Vec::new(),
            model_bindings: None,
            profiles: None,
            equivalence: None,
            providers: BTreeMap::new(),
            env,
            bundled_listing: Vec::new(),
            discovered: Vec::new(),
            disabled: Vec::new(),
            provider_order: Vec::new(),
            stored: Vec::new(),
            agent_db: std::path::PathBuf::new(),
            models_path: std::path::PathBuf::new(),
            cache_db_path: std::path::PathBuf::new(),
            keyless_providers: std::collections::HashSet::new(),
            provider_evidence_api_keys: HashMap::new(),
            descriptor_discovery_evidence: HashMap::new(),
            configured: BTreeMap::new(),
            provider_overrides: BTreeMap::new(),
            static_specs: HashMap::new(),
            registry: Default::default(),
            models_error: None,
        };
        registry.register_credentialless_descriptor_providers();
        registry
    }

    pub fn all(&self) -> &[Model] {
        &self.models
    }
    /// 원본 `getConfiguredProviderIds().includes(p) || getAll().some(m => m.provider === p)`: models.yml 공급자이거나
    /// 모델(번들 카탈로그 포함, 인증 여부 무관)이 하나라도 있는 공급자.
    pub fn knows_provider(&self, provider: &str) -> bool {
        self.configured.contains_key(provider)
            || self.models.iter().any(|m| m.provider == provider)
            || self.discovered.iter().any(|m| m.provider == provider)
            || crate::catalog::bundled_providers().any(|p| p == provider)
    }
    pub fn unsupported(&self) -> &[UnsupportedModel] {
        &self.unsupported
    }
    pub fn model_bindings(&self) -> Option<&Value> {
        self.model_bindings.as_ref()
    }
    /// `models.yml`의 `equivalence` 원본.
    pub fn equivalence(&self) -> Option<&Value> {
        self.equivalence.as_ref()
    }
    /// 원본 `AgentStorage.getModelUsageOrder`: `agent.db`의 `model_usage`를 `last_used_at` 내림차순으로 읽은 모델 키(`provider/id`).
    /// 파일이 없거나 표를 못 읽으면 빈 목록이다(원본도 실패하면 `[]`).
    pub fn usage_order(&self) -> Vec<String> {
        let Some(db) = sqlite_ro::Db::open(&self.agent_db) else { return Vec::new() };
        let Some(rows) = db.table_rows("model_usage") else { return Vec::new() };
        let mut keyed: Vec<(i64, String)> = rows
            .iter()
            .filter_map(|r| match (r.cols.first(), r.cols.get(1)) {
                (Some(sqlite_ro::Val::Text(key)), Some(sqlite_ro::Val::Int(at))) => Some((*at, key.clone())),
                _ => None,
            })
            .collect();
        keyed.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        keyed.into_iter().map(|(_, key)| key).collect()
    }
    /// `models.yml`의 `profiles` 원본.
    pub fn profiles(&self) -> Option<&Value> {
        self.profiles.as_ref()
    }
    /// 수락된 모델 프리셋 레지스트리(원본 `#acceptedPresets`). 읽기 실패면 `error`가 차 있고 프로필·프리셋은 비어 있다.
    pub fn preset_registry(&self) -> &crate::model_presets::Accepted {
        &self.registry
    }
    /// `models.yml` 파싱·검증 오류만 돌려준다(#8262/#8263 오류 분리).
    pub fn models_config_error(&self) -> Option<&str> {
        self.models_error.as_deref()
    }
    /// 수락된 모델 프리셋 레지스트리 오류만 돌려준다(#8262/#8263 오류 분리).
    pub fn preset_registry_error(&self) -> Option<String> {
        self.registry
            .error
            .as_ref()
            .map(|e| format!("Failed to load config file model-preset-registry, Registry error: {e}"))
    }
    /// 원본 `getError()`: models.yml 오류, 없으면 수락된 프리셋 레지스트리 오류(`model-preset-registry`, `Registry` 단계).
    pub fn config_error(&self) -> Option<String> {
        self.models_error.clone().or_else(|| self.preset_registry_error())
    }
    /// 공급자가 `models.yml`에서 `credential: store`를 선언했는가.
    pub fn declares_store_credential(&self, provider: &str) -> bool {
        self.providers.get(provider).is_some_and(|p| p.credential_store)
    }
    /// 원본 `hasContextWindowOverride`(#8171): `models.yml`이 이 모델에 양수 `contextWindow` 재정의를 적었는가.
    pub fn has_context_window_override(&self, provider: &str, id: &str) -> bool {
        let lp = provider.to_lowercase();
        let li = id.to_lowercase();
        self.override_index()
            .get(&lp)
            .and_then(|o| o.get(&li))
            .and_then(Value::as_object)
            .and_then(|ov| ov.get("contextWindow"))
            .and_then(Value::as_f64)
            .is_some_and(|v| v.is_finite() && v > 0.0)
    }
    /// 원본 `rendersAuthHeader`(#8135): 공급자가 `authHeader: true`이고 모델 자체에 `Authorization` 헤더가 없을 때 참.
    pub fn renders_auth_header(&self, model: &Model) -> bool {
        self.providers.get(&model.provider).is_some_and(|p| p.auth_header == Some(true))
            && !model.headers.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
    }
    /// 원본 `getRequestHeaders`(#8135): 공유 `Model`을 변경하지 않고 단일 요청용 헤더 사본을 돌려준다.
    pub fn request_headers(&self, model: &Model, api_key: Option<&str>) -> BTreeMap<String, String> {
        let mut headers = model.headers.clone();
        if self.renders_auth_header(model)
            && let Some(key) = api_key.filter(|k| !k.is_empty() && *k != "N/A")
        {
            headers.insert("Authorization".to_string(), format!("Bearer {key}"));
        }
        headers
    }
    /// 원본 요청별 사본 분리(#8135): `authHeader` 생성이 필요 없으면 원본 `Model` 참조를 그대로 돌려준다.
    pub fn prepare_request_model<'a>(&self, model: &'a Model, api_key: Option<&str>) -> std::borrow::Cow<'a, Model> {
        if !self.renders_auth_header(model) {
            return std::borrow::Cow::Borrowed(model);
        }
        let mut cloned = model.clone();
        cloned.headers = self.request_headers(model, api_key);
        std::borrow::Cow::Owned(cloned)
    }
    /// 원본 `filterMaterializedRegistryProfiles`가 보는 모델 목록(`this.#models`)의 provider/id.
    /// 원본 레지스트리는 자격과 무관하게 번들 모델 전부를 들고 있으므로 번들 전체·grok-build·이 레지스트리의 모델에
    /// 레지스트리가 실제로 만든 모델(같은 api 템플릿이 있어 합쳐진 것)을 더한다.
    pub fn registry_selector_models(&self) -> Vec<(String, String)> {
        let mut keys: Vec<(String, String)> = catalog::bundled().iter().map(|m| (m.provider.clone(), m.id.clone())).collect();
        keys.extend(grok_build_models(&self.env).into_iter().map(|m| (m.provider, m.id)));
        keys.extend(self.models.iter().map(|m| (m.provider.clone(), m.id.clone())));
        keys.extend(self.listing().into_iter().map(|m| (m.provider, m.id)));
        let mut by_provider: HashMap<&str, Vec<&Value>> = HashMap::new();
        for preset in &self.registry.presets {
            if let Some(provider) = preset.get("provider").and_then(Value::as_str) {
                by_provider.entry(provider).or_default().push(preset);
            }
        }
        for (provider, presets) in by_provider {
            let mut base: Vec<ListedModel> = catalog::bundled_provider(provider).to_vec();
            merge_registry_models(&mut base, &presets);
            keys.extend(base.into_iter().map(|m| (m.provider, m.id)));
        }
        keys
    }
    /// 프로필 가용성이 보는 공급자 인증(원본 `collectProfileAuthentication`: `kNoAuth` 또는 자격이 풀림).
    /// `auth: none` 공급자와 자격 없는 로컬·설명자 공급자는 자격 없이 쓰므로 인증된 것으로 센다(#7795).
    pub fn provider_authenticated(&self, provider: &str) -> bool {
        self.keyless_providers.contains(provider) || self.has_auth(provider)
    }
    /// 원본 `#effectiveProviderAuth`(`model-registry.ts:6752`)의 정적 근사: `key`(저장·환경·models.yml 키) | `oauth`(저장 OAuth만) | `keyless` | `unknown`.
    pub fn effective_credential(&self, provider: &str) -> &'static str {
        let creds = || self.stored.iter().filter(|c| c.provider == provider);
        let yml_key = self.providers.get(provider).is_some_and(|pa| {
            pa.api_key.as_ref().is_some_and(|k| resolve_config_value(k.expose(), &self.env).is_some()) || pa.api_key_env.as_deref().is_some_and(|n| self.env.get(n).is_some())
        });
        let env_key = provider_env_names(provider).iter().any(|n| self.env.get(n).is_some());
        if yml_key || env_key || creds().any(|c| c.kind == "api_key") {
            "key"
        } else if creds().any(|c| c.kind == "oauth") {
            "oauth"
        } else if self.provider_authenticated(provider) && !self.has_auth(provider) {
            "keyless"
        } else {
            "unknown"
        }
    }

    /// 인증 저장소·환경에 자격이 있는가(models.yml의 키는 세지 않는다): 선택기 공급자 순위의 `configured`.
    pub fn stored_or_env_auth(&self, provider: &str) -> bool {
        self.stored.iter().any(|c| c.provider == provider) || provider_env_names(provider).iter().any(|n| self.env.get(n).is_some())
    }

    pub fn find(&self, provider: &str, id: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.provider == provider && m.id == id)
    }

    /// `agent.db`의 비활성이 아닌 저장 자격 증명(`id` 순).
    pub fn stored_credentials(&self) -> &[StoredCredential] {
        &self.stored
    }

    /// models.yml이 이 공급자의 API 키를 정해 두었는가(원본 `#configOverrideRegistration`). 값은 키가 환경 변수에서 온 것인지(`envSourced`).
    /// `apiKey`가 이름이 아닌 값으로 풀리면 거짓(리터럴), `apiKeyEnv`나 환경 변수 이름으로 풀리면 참이다.
    pub fn config_key_override(&self, provider: &str) -> Option<bool> {
        let pa = self.providers.get(provider)?;
        if let Some(k) = pa.api_key.as_ref()
            && resolve_config_value(k.expose(), &self.env).is_some()
        {
            return Some(self.env.get(k.expose()).is_some());
        }
        pa.api_key_env.as_deref().filter(|n| self.env.get(n).is_some()).map(|_| true)
    }

    /// models.yml이 정한 이 공급자의 API 키 값(`apiKey` 해석 → `apiKeyEnv`, 원본 `peekApiKey`의 설정 키 몫).
    pub fn config_api_key(&self, provider: &str) -> Option<String> {
        let pa = self.providers.get(provider)?;
        pa.api_key.as_ref().and_then(|k| resolve_config_value(k.expose(), &self.env)).or_else(|| pa.api_key_env.as_deref().and_then(|n| self.env.get(n)))
    }

    /// 공급자 환경 변수 키(원본 `getEnvApiKey`의 환경 변수 표 몫).
    pub fn provider_env_key(&self, provider: &str) -> Option<String> {
        provider_env_names(provider).iter().find_map(|n| self.env.get(n))
    }

    /// API 키: models.yml `apiKey`(문자열 해석) → `apiKeyEnv` → `agent.db`의 `api_key` 저장 자격 → 프로바이더 환경변수 표.
    /// 저장된 OAuth 자격은 만료 전 액세스 토큰, 만료됐으면 `set_oauth_refresh_hook`이 심은 갱신 훅의 결과.
    /// 원본 `#getApiKeyOrNoAuth`(`model-registry.ts:7412`): 자격 없이 쓰는 선택 인증 공급자(vllm·sglang·opencodex)는 키가 없으면
    /// 자리표시 `N/A`(`kNoAuth`)를 돌려준다. vllm의 로컬 토큰 `vllm-local`은 환경 키나 `N/A`로 바꾼다.
    pub fn api_key(&self, model: &Model) -> Option<String> {
        let key = self.provider_api_key(&model.provider, true, Some(&model.id), Some(&model.base_url));
        if !self.keyless_providers.contains(&model.provider) {
            return key;
        }
        if model.provider == "vllm" && key.as_deref() == Some("vllm-local") {
            return Some(self.env.get("VLLM_API_KEY").unwrap_or_else(|| "N/A".to_string()));
        }
        key.or_else(|| (!self.has_auth(&model.provider)).then(|| "N/A".to_string()))
    }

    /// 저장 행 하나의 키(원본 `credentialSelector: {kind: "id"}`로 푸는 것): api_key는 값 해석(`!명령`·환경 변수 이름), OAuth는 만료 60초 전까지의 액세스 토큰.
    /// 갱신은 하지 않는다.
    pub fn stored_row_key(&self, row: &StoredCredential) -> Option<String> {
        let v = serde_json::from_str::<Value>(&row.data).ok()?;
        if row.kind == "api_key" {
            return resolve_config_value(v.get("key")?.as_str()?, &self.env);
        }
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as f64;
        let expires = v.get("expires")?.as_f64()?;
        if expires.is_finite() && now_ms + 60_000.0 < expires { crate::auth_store::oauth_api_key(&row.provider, &v) } else { None }
    }

    /// [`ModelRegistry::api_key`]가 풀 자격의 종류(원본 `getSessionCredentialType`): `"api_key"`|`"oauth"`.
    /// 원격 압축 끝점 해석(`openai`의 OAuth 강제 주소)에서만 쓴다. 선택 순서는 `provider_api_key`와 같다.
    pub fn credential_type(&self, provider: &str) -> Option<&'static str> {
        if let Some(pa) = self.providers.get(provider) {
            if pa.api_key.as_ref().and_then(|k| resolve_config_value(k.expose(), &self.env)).is_some() {
                return Some("api_key");
            }
            if pa.api_key_env.as_deref().and_then(|n| self.env.get(n)).is_some() {
                return Some("api_key");
            }
        }
        let usable_api_key = self.stored.iter().filter(|c| c.provider == provider && c.kind == "api_key").any(|c| {
            serde_json::from_str::<Value>(&c.data).ok().and_then(|v| v.get("key")?.as_str().map(str::to_string)).is_some_and(|k| resolve_config_value(&k, &self.env).is_some())
        });
        if usable_api_key {
            return Some("api_key");
        }
        if self.stored.iter().any(|c| c.provider == provider && c.kind == "oauth") {
            return Some("oauth");
        }
        provider_env_names(provider).iter().any(|n| self.env.get(n).is_some()).then_some("api_key")
    }

    /// [`ModelRegistry::api_key`]의 공급자 단위 본체. `refresh_oauth`가 거짓이면 만료된 저장 OAuth 자격을 갱신하지 않는다
    /// (원본 `peekApiKey`: 디스커버리는 키만 엿보고 OAuth 갱신을 일으키지 않는다).
    /// `model_id`는 사용 한도 막힘(`auth_store::blocked_until`)을 볼 모델이다. `None`이면 모델 범위 막힘까지 모두 막힌 것으로 본다.
    /// `base_url`은 모델의 주소로, 사용량 캐시 키(`usage_cache:report:<공급자>:<주소>:…`)를 만든다.
    fn provider_api_key(&self, provider: &str, refresh_oauth: bool, model_id: Option<&str>, base_url: Option<&str>) -> Option<String> {
        // models.yml 키: 값 그대로 적은 키는 바로 이긴다. 환경 변수에서 온 키(`apiKeyEnv`·변수 이름인 `apiKey`)는 저장 api_key 행에 진다
        // (원본 `#resolveStoredApiKeyOverEnvConfig`: `auth login`으로 넣은 키는 관리되는 키다). 저장 OAuth 행에는 이긴다.
        let config_key = self.providers.get(provider).and_then(|pa| {
            if let Some(k) = pa.api_key.as_ref().and_then(|k| resolve_config_value(k.expose(), &self.env)) {
                let env_sourced = pa.api_key.as_ref().is_some_and(|k| self.env.get(k.expose()).is_some());
                return Some((k, env_sourced));
            }
            pa.api_key_env.as_deref().and_then(|n| self.env.get(n)).map(|v| (v, true))
        });
        if let Some((k, false)) = &config_key {
            return Some(k.clone());
        }
        // 세션에 고정한 행(`--credential`)이 있으면 그 행만, 선호 행(`--prefer-credential`)이 있으면 그 행을 앞세운다.
        let storage = if provider == "openai-codex-device" { "openai-codex" } else { provider };
        let pin = crate::auth_store::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).copied();
        let rows = || self.stored.iter().filter(|c| c.provider == provider && pin.is_none_or(|p| c.id == p));
        // 원본 `#selectApiKeyCredential`/`#getCredentialOrder`: 같은 종류 행끼리 세션 id 해시(`xxHash32 % 행 수`)번째부터 돌려 세운다.
        // 아직 풀리지 않은 `!명령` 키는 바로 쓸 수 있는 키 뒤로 간다(`storedApiKeyUsability` 순위, 안정 정렬).
        // 사용 한도로 막힌 행은 막히지 않은 행이 하나라도 있으면 뺀다(원본 `unblocked.length > 0 ? unblocked : ordered`; 모델을 가리지 않고 본다).
        let mut key_rows: Vec<&StoredCredential> = rows().filter(|c| c.kind == "api_key").collect();
        crate::auth_store::rotate_for_session(&mut key_rows);
        if key_rows.iter().any(|c| crate::auth_store::blocked_until(storage, "api_key", c.id, None).is_none()) {
            key_rows.retain(|c| crate::auth_store::blocked_until(storage, "api_key", c.id, None).is_none());
        }
        key_rows.sort_by_key(|c| serde_json::from_str::<Value>(&c.data).ok().and_then(|v| v.get("key")?.as_str().map(|k| k.starts_with('!'))).unwrap_or(false));
        let stored = key_rows.iter().find_map(|c| {
            let key = serde_json::from_str::<Value>(&c.data).ok()?.get("key")?.as_str()?.to_string();
            let resolved = resolve_config_value(&key, &self.env)?;
            // 엿보기(`refresh_oauth` 거짓)는 세션 포인터를 바꾸지 않는다. 원본 `getApiKey`는 api_key 행도 세션에 기록한다.
            if refresh_oauth {
                crate::auth_store::record_session_row(storage, c.id);
            }
            Some(resolved)
        });
        if let Some((k, true)) = config_key {
            return stored.or(Some(k));
        }
        // OAuth 행도 같은 해시 순서에서 시작하고, 세션 포인터 행(`/credential`·직전 사용 행) 다음 `--prefer-credential` 행이 맨 앞으로 온다.
        let mut candidates: Vec<&StoredCredential> = rows().filter(|c| c.kind == "oauth").collect();
        if refresh_oauth {
            // 실제 요청 해석은 캐시된 사용량 보고서로 순위를 매기고 소진된 행을 막는다(원본 `#rankOAuthSelections`·`#tryOAuthCredential`).
            candidates = crate::usage_rank::order_for_request(candidates, provider, storage, model_id, base_url, &self.agent_db, pin.is_some(), |c| c.id, |c| {
                serde_json::from_str::<Value>(&c.data).ok().and_then(|v| v.as_object().cloned())
            });
        } else {
            crate::auth_store::order_oauth_candidates(&mut candidates, storage, |c| c.id);
        }
        // 원본 `#resolveOAuthSelection`: 이 모델에 사용 한도로 막힌 행은 건너뛰고, 모두 막혔으면 맨 앞 행을 그대로 쓴다(`allowBlocked`).
        if candidates.iter().any(|c| crate::auth_store::blocked_until(storage, "oauth", c.id, model_id).is_none()) {
            candidates.retain(|c| crate::auth_store::blocked_until(storage, "oauth", c.id, model_id).is_none());
        } else {
            candidates.truncate(1);
        }
        // 저장된 OAuth 자격은 만료 60초 전까지의 액세스 토큰을 쓴다. 맨 앞 행이 만료됐으면 다른 행으로 건너뛰기 전에 훅이 같은 순서로
        // 갱신을 시도한다(원본은 앞 행을 갱신해 쓴다: 세션 포인터·선호 행이 만료 하나로 밀려나지 않는다). 훅은 갱신한 새 키를 `agent.db`에 다시 쓴다.
        let stored = stored.or_else(|| {
            let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as f64;
            let fresh_key = |c: &StoredCredential| -> Option<String> {
                let v = serde_json::from_str::<Value>(&c.data).ok()?;
                let expires = v.get("expires")?.as_f64()?;
                let key = if expires.is_finite() && now_ms + 60_000.0 < expires { crate::auth_store::oauth_api_key(provider, &v) } else { None }?;
                // 엿보기(`refresh_oauth` 거짓)는 세션 포인터를 바꾸지 않는다(원본 `peekApiKey`).
                if refresh_oauth {
                    crate::auth_store::record_session_row(storage, c.id);
                }
                Some(key)
            };
            let first = candidates.first()?;
            if let Some(key) = fresh_key(first) {
                return Some(key);
            }
            if refresh_oauth
                && !self.agent_db.as_os_str().is_empty()
                && let Some(key) = OAUTH_REFRESH_HOOK.get().and_then(|hook| hook(&self.agent_db, provider, &candidates.iter().map(|c| c.id).collect::<Vec<_>>()))
            {
                return Some(key);
            }
            candidates.iter().skip(1).find_map(|c| fresh_key(c))
        });
        let from_env = stored.or_else(|| provider_env_names(provider).iter().find_map(|n| self.env.get(n)));
        if provider == "google-vertex" { from_env.or_else(|| self.vertex_adc_key()) } else { from_env }
    }

    fn pick_preferred<'a>(cands: &[&'a Model]) -> Option<&'a Model> {
        cands.iter().copied().min_by(|a, b| (a.provider == "openrouter", a.id.len()).cmp(&(b.provider == "openrouter", b.id.len())))
    }

    fn strict_exact(&self, selector: &str) -> Option<&Model> {
        if let Some((prov, id)) = selector.split_once('/').filter(|(p, _)| !p.is_empty()) {
            if let Some(m) = self.find(prov, id) {
                return Some(m);
            }
            let lp = prov.to_lowercase();
            let li = id.to_lowercase();
            let c: Vec<&Model> = self.models.iter().filter(|m| m.provider.to_lowercase() == lp && m.id.to_lowercase() == li).collect();
            return Self::pick_preferred(&c);
        }
        let l = selector.to_lowercase();
        let c: Vec<&Model> = self.models.iter().filter(|m| m.id.to_lowercase() == l).collect();
        Self::pick_preferred(&c)
    }

    fn fuzzy(&self, selector: &str) -> Option<&Model> {
        if selector.contains('/') {
            return None;
        }
        let l = selector.to_lowercase();
        let cands: Vec<&Model> =
            self.models.iter().filter(|m| m.id.to_lowercase().contains(&l) || m.name.to_lowercase().contains(&l)).collect();
        let aliases: Vec<&Model> = cands.iter().copied().filter(|m| is_alias_id(&m.id)).collect();
        if !aliases.is_empty() {
            return Self::pick_preferred(&aliases);
        }
        let best_id = cands.iter().map(|m| m.id.as_str()).max()?;
        let same: Vec<&Model> = cands.iter().copied().filter(|m| m.id == best_id).collect();
        Self::pick_preferred(&same)
    }

    fn glob(&self, selector: &str) -> Option<&Model> {
        if !selector.contains(['*', '?', '[']) {
            return None;
        }
        let pat: Vec<char> = selector.to_lowercase().chars().collect();
        let c: Vec<&Model> = self
            .models
            .iter()
            .filter(|m| {
                let full: Vec<char> = format!("{}/{}", m.provider, m.id).to_lowercase().chars().collect();
                let id: Vec<char> = m.id.to_lowercase().chars().collect();
                glob_match(&pat, &full) || glob_match(&pat, &id)
            })
            .collect();
        Self::pick_preferred(&c)
    }

    fn match_selector(&self, selector: &str) -> Option<&Model> {
        self.strict_exact(selector).or_else(|| self.fuzzy(selector)).or_else(|| self.glob(selector))
    }

    /// 선택자(`provider/model`, 부분 문자열, glob, 선택적 `:thinking` 접미)를 모델로 해석한다.
    /// `off`/`inherit`/잘못된 접미는 `None` 수준으로 돌려준다.
    pub fn resolve(&self, pattern: &str) -> Result<(Model, Option<Effort>), String> {
        let selector = pattern.trim();
        if self.models.is_empty() {
            return Err("No models available. Check your installation or add models to models.json.".to_string());
        }
        let found = self.match_selector(selector).map(|m| (m, None)).or_else(|| {
            let colon = selector.rfind(':')?;
            if let Some(slash) = selector.find('/')
                && colon < slash {
                    return None;
                }
            let (head, suffix) = (selector.get(..colon)?, selector.get(colon + 1..)?);
            let m = self.match_selector(head)?;
            let effort = if is_thinking_suffix(suffix) { Effort::parse(suffix) } else { None };
            Some((m, effort))
        });
        match found {
            Some((m, e)) => Ok((m.clone(), e)),
            None => {
                if let Some((prov, _)) = selector.split_once('/')
                    && !prov.is_empty() && !self.models.iter().any(|m| m.provider == prov) {
                        return Err(format!("Unknown provider \"{prov}\". Use --list-models to see available providers/models."));
                    }
                Err(format!("Model \"{selector}\" not found. Use --list-models to see available models."))
            }
        }
    }

    /// 후보 모델만 가진 사본(공급자·가용성으로 좁혀 `resolve`를 돌릴 때 쓴다).
    pub fn with_models(&self, models: Vec<Model>) -> ModelRegistry {
        ModelRegistry { models, ..self.clone() }
    }

    /// 원본 `resolveCliModel`(`model-resolver.ts:1605`): `--provider`로 후보를 좁힌 뒤 `--model`을 해석한다.
    /// 공급자는 대소문자를 가리지 않고 찾고, 모델 입력이 `<공급자>/` 접두로 시작하면 접두를 뗀다. 먼저 `<공급자>/<패턴>` 정확 해석을
    /// 해 보고 안 되면 패턴만으로 해석한다. 오류 문구는 원본과 같다(`Unknown provider …`, `Model "<선택자>" not found. …`).
    /// 원본과 다른 점: 정식(canonical) 모델 표와 사용 순서 선호(`ModelMatchPreferences`)는 이 구현에 없다. 후보도 자격 있는 모델뿐이다.
    /// 원본이 `getAll()`로 푸는 명시한 `--model`·브로커 `model.resolve`는 `cli_resolve.rs`의 `resolve_cli_all`이 맡는다.
    pub fn resolve_cli(&self, provider: Option<&str>, model: &str) -> Result<(Model, Option<Effort>), String> {
        if self.models.is_empty() {
            return Err("No models available. Check your installation or add models to models.json.".to_string());
        }
        let Some(cli_provider) = provider else { return self.resolve(model) };
        let Some(found) = self.models.iter().find(|m| m.provider.to_lowercase() == cli_provider.to_lowercase()).map(|m| m.provider.clone()) else {
            return Err(format!("Unknown provider \"{cli_provider}\". Use --list-models to see available providers/models."));
        };
        let input = model.trim();
        let prefix = format!("{found}/");
        let pattern = if input.to_lowercase().starts_with(&prefix.to_lowercase()) { &input[prefix.len()..] } else { input };
        let narrowed = self.with_models(self.models.iter().filter(|m| m.provider.to_lowercase() == found.to_lowercase()).cloned().collect());
        let selector = format!("{found}/{pattern}");
        narrowed
            .resolve(&selector)
            .or_else(|_| narrowed.resolve(pattern))
            .map_err(|_| format!("Model \"{selector}\" not found. Use --list-models to see available models."))
    }

    /// 원본 `resolveModelScope`(`model-resolver.ts:1470`): `--models`·`enabledModels` 패턴을 인증된 모델 집합에서 풀어 순서대로
    /// 모은다(같은 모델·같은 thinking은 한 번만). 글롭(`*`·`?`·`[`)은 맞는 모델을 전부, 아니면 `resolve`로 하나를 고른다.
    /// 맞는 모델이 없으면 건너뛰고 경고를 `warnings`에 남긴다(원본은 `logger.warn`).
    /// 원본과 다른 점: 정식 모델 표(`resolveExactCanonicalScopePattern`)와 thinking 단계의 모델별 보정은 하지 않는다.
    pub fn resolve_scope(&self, patterns: &[String], warnings: &mut Vec<String>) -> Vec<ScopedModel> {
        let available = self.with_models(self.models.iter().filter(|m| self.provider_authenticated(&m.provider)).cloned().collect());
        let mut out: Vec<ScopedModel> = Vec::new();
        let mut add = |model: Model, thinking: Option<Effort>, explicit: bool| {
            let dup = out.iter().any(|e| e.model.provider == model.provider && e.model.id == model.id && e.thinking == thinking && e.explicit == explicit);
            if !dup {
                out.push(ScopedModel { model, thinking, explicit });
            }
        };
        for pattern in patterns {
            // 끝의 `:단계`가 올바른 thinking 단계일 때만 접미사로 뗀다(`splitSelectorThinkingSuffix`).
            let (head, suffix) = match pattern.rfind(':') {
                Some(i) if is_thinking_suffix(&pattern[i + 1..]) => (&pattern[..i], Some(&pattern[i + 1..])),
                _ => (pattern.as_str(), None),
            };
            let explicit = matches!(suffix, Some(level) if level != "inherit");
            let thinking = suffix.and_then(Effort::parse);
            if pattern.contains(['*', '?', '[']) {
                let glob = if suffix.is_some() { head } else { pattern.as_str() };
                let pat: Vec<char> = glob.to_lowercase().chars().collect();
                let matching: Vec<&Model> = available
                    .models
                    .iter()
                    .filter(|m| glob_match(&pat, &format!("{}/{}", m.provider, m.id).to_lowercase().chars().collect::<Vec<_>>()) || glob_match(&pat, &m.id.to_lowercase().chars().collect::<Vec<_>>()))
                    .collect();
                if matching.is_empty() {
                    warnings.push(format!("No models match pattern \"{pattern}\""));
                }
                for m in matching {
                    add(m.clone(), thinking, explicit);
                }
                continue;
            }
            match available.resolve(pattern) {
                Ok((model, effort)) => {
                    let thinking = if explicit { thinking.or(effort) } else { effort };
                    add(model, thinking, explicit);
                }
                Err(_) => warnings.push(format!("No models match pattern \"{pattern}\"")),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn 발견_증거_주소는_끝_슬래시와_기본_포트를_떼고_질의는_남긴다() {
        use crate::model_manager::normalize_discovery_evidence_endpoint as n;
        assert_eq!(n("https://api.z.ai/api/anthropic/"), "https://api.z.ai/api/anthropic");
        assert_eq!(n("https://api.z.ai:443/api/anthropic"), "https://api.z.ai/api/anthropic");
        assert_eq!(n("https://127.0.0.1:8443/api/anthropic"), "https://127.0.0.1:8443/api/anthropic");
        assert_eq!(n("https://h/"), "https://h");
        assert_eq!(n("https://h/v1/?a=1#f"), "https://h/v1?a=1");
        assert_eq!(n("not a url//"), "not a url");
        assert_ne!(n("https://127.0.0.1:1/api/anthropic"), n("https://api.z.ai/api/anthropic"));
    }

    #[test]
    fn 호스트_목록은_자격과_무관하게_번들_전체를_provider_순으로_싣고_yml이_이긴다() {
        let yaml = "providers:\n  anthropic:\n    baseUrl: http://x/v1\n    api: openai-completions\n    apiKey: k\n    models:\n    - id: claude-haiku-4-5\n      name: 내것\n";
        let reg = ModelRegistry::from_yaml(yaml, CredentialEnv::from_map(Default::default())).unwrap();
        let all = reg.host_listing();
        assert!(all.len() > 1000, "자격이 없어도 번들 전체가 나온다: {}", all.len());
        // 확장 공급자(grok-build)는 정렬된 번들·yml 뒤에 붙는다.
        let ext = all.iter().rev().take_while(|m| m.provider == "grok-build").count();
        assert!(ext > 0, "grok-build 확장 모델이 끝에 붙는다");
        let sorted = &all[..all.len() - ext];
        assert!(sorted.windows(2).all(|w| w[0].provider <= w[1].provider));
        assert!(sorted.iter().all(|m| m.provider != "grok-build"));
        let mine: Vec<_> = all.iter().filter(|m| m.provider == "anthropic" && m.id == "claude-haiku-4-5").collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].name, "내것");
        assert!(reg.is_configured("anthropic", "claude-haiku-4-5"));
        assert!(!reg.is_configured("anthropic", "claude-fable-5"));
    }

    use super::*;

    fn listed(provider: &str, id: &str, api: &str, base_url: &str, compat: Value) -> ListedModel {
        let value = serde_json::json!({"id": id, "provider": provider, "name": id, "api": api, "baseUrl": base_url, "contextWindow": 1000, "maxTokens": 100, "compat": compat});
        catalog::convert_value(&value).unwrap()
    }

    #[test]
    fn 레지스트리_프리셋은_같은_모델의_메타데이터를_덮고_요청_경로는_지킨다() {
        let mut base = vec![listed("p", "a", "openai-completions", "https://p/v1", serde_json::json!({"x": 1}))];
        let same = serde_json::json!({"id": "a", "provider": "p", "name": "A2", "api": "openai-completions", "reasoning": true, "input": ["text"], "contextWindow": 2000, "maxTokens": 200, "compat": {"y": 2}});
        merge_registry_models(&mut base, &[&same]);
        let m = base[0].model.as_ref().unwrap();
        assert_eq!((m.name.as_str(), m.context_window, m.max_tokens, m.reasoning, m.base_url.as_str()), ("A2", 2000, 200, true, "https://p/v1"));
        assert_eq!(m.compat, serde_json::json!({"x": 1, "y": 2}));
        // api가 다르면 이름·비용·한도만 받는다.
        let other_api = serde_json::json!({"id": "a", "provider": "p", "name": "A3", "api": "openai-responses", "reasoning": false, "input": ["text"], "contextWindow": 3000, "maxTokens": 300});
        merge_registry_models(&mut base, &[&other_api]);
        let m = base[0].model.as_ref().unwrap();
        assert_eq!((m.name.as_str(), m.context_window, m.reasoning, m.api.as_str()), ("A3", 3000, true, "openai-completions"));
    }

    #[test]
    fn 새_레지스트리_모델은_같은_api_템플릿이_하나로_맞을_때만_생긴다() {
        let fresh = serde_json::json!({"id": "n", "provider": "p", "name": "N", "api": "openai-completions", "input": ["text"], "contextWindow": 10, "maxTokens": 5});
        let mut agree = vec![
            listed("p", "a", "openai-completions", "https://p/v1", serde_json::json!({"k": 1, "only": true})),
            listed("p", "b", "openai-completions", "https://p/v1", serde_json::json!({"k": 1})),
        ];
        merge_registry_models(&mut agree, &[&fresh]);
        assert_eq!(agree.len(), 3);
        let m = agree[2].model.as_ref().unwrap();
        assert_eq!((m.base_url.as_str(), &m.compat), ("https://p/v1", &serde_json::json!({"k": 1})));
        let mut disagree = vec![listed("p", "a", "openai-completions", "https://p/v1", Value::Null), listed("p", "b", "openai-completions", "https://q/v1", Value::Null)];
        merge_registry_models(&mut disagree, &[&fresh]);
        assert_eq!(disagree.len(), 2);
        let mut none = vec![listed("p", "a", "openai-responses", "https://p/v1", Value::Null)];
        merge_registry_models(&mut none, &[&fresh]);
        assert_eq!(none.len(), 1);
    }
    use std::fs;

    fn env(pairs: &[(&str, &str)]) -> CredentialEnv {
        CredentialEnv::from_map(pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect())
    }

    const YAML: &str = r#"
providers:
  my-provider:
    baseUrl: https://api.example.com/v1
    apiKey: MY_PROVIDER_API_KEY
    api: openai-completions
    headers: { X-Team: platform, X-Token: TEAM_TOKEN, X-Empty: "!exit 1" }
    compat: { supportsStore: false, maxTokensField: max_tokens }
    models:
      - id: some-model-id
        name: Some Model
        reasoning: true
        input: [text, image]
        contextWindow: 200000
        maxTokens: 8192
        cost: { input: 1, output: 2, cacheRead: 0.5, cacheWrite: 1.5 }
        headers: { X-Team: override }
        compat: { maxTokensField: max_completion_tokens }
        thinking: { minLevel: low, maxLevel: high, mode: effort, defaultLevel: medium }
        wireModelId: wire-x
      - id: plain-model
  anth:
    baseUrl: https://anthropic.example.com
    apiKeyEnv: ANTH_KEY
    api: anthropic-messages
    models:
      - id: claude-sonnet-4-5-20250929
      - id: claude-sonnet-4-5
      - id: claude-sonnet-4-6-20260101
  odd:
    baseUrl: https://odd.example.com
    apiKey: lit
    api: cursor-agent
    models:
      - id: gemini-x
        name: Gemini X
  compat:
    openaiCompat: { baseUrl: "https://c.example.com/v1", apiKeyEnv: COMPAT_KEY }
    models:
      - id: c-model
modelBindings:
  modelRoles:
    default: my-provider/some-model-id:high
"#;

    fn registry() -> ModelRegistry {
        ModelRegistry::from_yaml(YAML, env(&[("MY_PROVIDER_API_KEY", "sk-from-env"), ("TEAM_TOKEN", "tok"), ("ANTH_KEY", "anth-secret")]))
            .unwrap()
    }

    #[test]
    fn 감사된_호스트와_anthropic_api는_yml의_thinking을_유지한다() {
        let yaml = "providers:\n  a:\n    baseUrl: https://api.openai.com/v1\n    apiKey: k\n    api: openai-completions\n    models:\n      - {id: m, reasoning: true, thinking: {minLevel: low, maxLevel: high, mode: effort, defaultLevel: medium}}\n  b:\n    baseUrl: http://127.0.0.1:9\n    apiKey: k\n    api: anthropic-messages\n    models:\n      - {id: n, reasoning: true, thinking: {minLevel: low, maxLevel: high, mode: budget}}\n      - {id: off, reasoning: false, thinking: {minLevel: low, maxLevel: high, mode: budget}}\n";
        let r = ModelRegistry::from_yaml(yaml, env(&[])).unwrap();
        let t = r.find("a", "m").unwrap().thinking.as_ref().unwrap();
        assert_eq!(t.levels, ["low", "medium", "high"]);
        assert_eq!(t.default_level.as_deref(), Some("medium"));
        assert_eq!(r.find("b", "n").unwrap().thinking.as_ref().unwrap().levels, ["low", "medium", "high"]);
        assert!(r.find("b", "off").unwrap().thinking.is_none(), "reasoning이 아니면 thinking도 없다");
    }

    #[test]
    fn 프로바이더_기본값_상속과_모델_재정의() {
        let r = registry();
        let m = r.find("my-provider", "some-model-id").unwrap();
        assert_eq!(m.api, Api::OpenAiCompletions);
        assert_eq!(m.base_url, "https://api.example.com/v1");
        assert_eq!(m.name, "Some Model");
        assert!(m.reasoning && m.supports_images());
        assert_eq!((m.context_window, m.max_tokens), (200_000, 8192));
        assert_eq!(m.cost.cache_write, 1.5);
        assert_eq!(m.wire_id(), "wire-x");
        assert_eq!(m.headers.get("X-Team").map(String::as_str), Some("override"), "모델 헤더가 프로바이더 헤더를 덮는다");
        assert_eq!(m.headers.get("X-Token").map(String::as_str), Some("tok"), "헤더 값도 env 해석");
        assert!(!m.headers.contains_key("X-Empty"), "해석 결과가 비면 헤더 생략");
        assert_eq!(m.compat["maxTokensField"], "max_completion_tokens");
        assert_eq!(m.compat["supportsStore"], false);
        // 원본 실측(`--list-models`): 감사되지 않은 호환 호스트의 reasoning 모델은 thinking이 버려져 "yes"로 나온다.
        assert!(m.thinking.is_none());
        let p = r.find("my-provider", "plain-model").unwrap();
        assert_eq!((p.context_window, p.max_tokens), (128_000, 16_384));
        assert_eq!(p.input, ["text"]);
        assert_eq!(p.name, "plain-model");
        assert!(p.compat.get("maxTokensField").is_some());
        assert_eq!(r.model_bindings().unwrap()["modelRoles"]["default"], "my-provider/some-model-id:high");
    }

    #[test]
    fn 프로필_원본과_공급자_인증을_읽는다() {
        let yaml = "providers:\n  keyless:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models: [{id: m}]\n  keyed:\n    baseUrl: https://y\n    apiKeyEnv: G162_NOPE\n    api: openai-responses\n    models: [{id: n}]\nprofiles:\n  mine:\n    required_providers: [keyless]\n    model_mapping: {default: keyless/m}\n";
        let r = ModelRegistry::from_yaml(yaml, CredentialEnv::from_map(Default::default())).unwrap();
        assert_eq!(r.profiles().unwrap()["mine"]["required_providers"][0], "keyless");
        assert!(r.provider_authenticated("keyless"), "auth: none 공급자는 자격 없이 쓴다");
        assert!(!r.provider_authenticated("keyed"), "키가 없는 공급자는 인증되지 않았다");
        assert!(!r.provider_authenticated("nowhere"));
    }

    #[test]
    fn 지원하지_않는_api는_unsupported_목록으로_간다() {
        let r = registry();
        assert!(r.find("odd", "gemini-x").is_none());
        assert_eq!(
            r.unsupported(),
            [UnsupportedModel { provider: "odd".into(), id: "gemini-x".into(), name: "Gemini X".into(), api: "cursor-agent".into() }]
        );
    }

    #[test]
    fn openai_compat는_api와_compat_기본값을_준다() {
        let r = registry();
        let m = r.find("compat", "c-model").unwrap();
        assert_eq!(m.api, Api::OpenAiCompletions);
        assert_eq!(m.base_url, "https://c.example.com/v1");
        assert_eq!(m.compat["supportsDeveloperRole"], false);
        assert_eq!(m.compat["supportsReasoningEffort"], false);
    }

    #[test]
    fn api_key는_설정_apikey_apikeyenv_프로바이더표_순이다() {
        let r = registry();
        let m = r.find("my-provider", "plain-model").unwrap();
        assert_eq!(r.api_key(m).as_deref(), Some("sk-from-env"), "apiKey가 env 이름이면 환경변수 값");
        let a = r.find("anth", "claude-sonnet-4-5").unwrap();
        assert_eq!(r.api_key(a).as_deref(), Some("anth-secret"));
        let c = r.find("compat", "c-model").unwrap();
        assert_eq!(r.api_key(c), None, "COMPAT_KEY 미설정이면 키 없음");

        // 리터럴 폴백: 환경에 없으면 문자열 자체.
        let lit = ModelRegistry::from_yaml(
            "providers:\n  p:\n    baseUrl: https://x\n    apiKey: literal-key\n    api: openai-responses\n    models: [{id: m}]\n",
            env(&[]),
        )
        .unwrap();
        assert_eq!(lit.api_key(lit.find("p", "m").unwrap()).as_deref(), Some("literal-key"));

        // 프로바이더 환경변수 표.
        let table = ModelRegistry::from_models(
            vec![Model { provider: "groq".into(), ..lit.find("p", "m").unwrap().clone() }],
            env(&[("GROQ_API_KEY", "gq")]),
        );
        assert_eq!(table.api_key(&table.all()[0]).as_deref(), Some("gq"));
    }

    #[test]
    fn 명령_apikey는_stdout을_쓰고_실패하면_다음_소스로_간다() {
        let r = ModelRegistry::from_yaml(
            "providers:\n  p:\n    baseUrl: https://x\n    apiKey: '!printf cmd-key'\n    api: openai-responses\n    models: [{id: m}]\n  q:\n    baseUrl: https://x\n    apiKey: '!exit 3'\n    apiKeyEnv: Q_KEY\n    api: openai-responses\n    models: [{id: m}]\n",
            env(&[("Q_KEY", "q-fallback")]),
        )
        .unwrap();
        assert_eq!(r.api_key(r.find("p", "m").unwrap()).as_deref(), Some("cmd-key"));
        assert_eq!(r.api_key(r.find("q", "m").unwrap()).as_deref(), Some("q-fallback"));
    }

    #[test]
    fn 시크릿은_debug에_나오지_않는다() {
        let r = registry();
        let dbg = format!("{r:?} {:?}", env(&[("A", "very-secret-value")]));
        assert!(!dbg.contains("anth-secret") && !dbg.contains("very-secret-value") && !dbg.contains("MY_PROVIDER_API_KEY"), "{dbg}");
        assert_eq!(format!("{:?}", Secret::new("abc")), "Secret(***)");
    }

    #[test]
    fn 스키마_오류는_원본_형식이다() {
        let e = ModelRegistry::from_yaml("providers:\n  p:\n    baseUrl: https://x\n    bogus: 1\n", env(&[])).unwrap_err();
        assert_eq!(e, "Failed to load config file models, Schema error: /providers/p: Unrecognized key: \"bogus\"");
        let e = ModelRegistry::from_yaml("nope: 1\nproviders:\n  p:\n    baseUrl: 5\n", env(&[])).unwrap_err();
        assert_eq!(
            e,
            "Failed to load config file models, Schema error:\n  - /providers/p/baseUrl: Invalid input: expected string, received number\n  - root: Unrecognized key: \"nope\""
        );
    }

    #[test]
    fn 의미_검증_오류_문구() {
        let e = ModelRegistry::from_yaml("providers:\n  p:\n    models: [{id: m}]\n", env(&[])).unwrap_err();
        assert_eq!(e, "Failed to load config file models, Validate(models) error: Provider p: \"baseUrl\" is required when defining custom models.");
        let e = ModelRegistry::from_yaml("providers:\n  p:\n    baseUrl: https://x\n    api: openai-responses\n    models: [{id: m}]\n", env(&[])).unwrap_err();
        assert!(e.starts_with("Failed to load config file models, Validate(models) error: Provider p: custom models need a credential source, but none is configured."), "{e}");
        let e = ModelRegistry::from_yaml("providers:\n  p: {}\n", env(&[])).unwrap_err();
        assert!(e.starts_with("Failed to load config file models, Validate(models) error: Provider p: must specify \"baseUrl\""), "{e}");
        let e = ModelRegistry::from_yaml("providers:\n  p:\n    baseUrl: https://x\n    apiKey: k\n    models: [{id: m}]\n", env(&[])).unwrap_err();
        assert_eq!(e, "Failed to load config file models, Validate(models) error: Provider p, model m: no \"api\" specified. Set at provider or model level.");
        // auth: none이면 자격 소스 없이 허용된다.
        assert!(ModelRegistry::from_yaml("providers:\n  p:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models: [{id: m}]\n", env(&[])).is_ok());
    }

    /// zod 4.4.3 실측 차례: 객체는 모양의 키 차례, 모르는 키는 그 객체 끝, 레코드는 이름 차례. `int` 위반은 범위 검사를 멈춘다.
    /// 의미 검증은 스키마 검사가 모두 통과한 뒤에만 보인다.
    #[test]
    fn 스키마_위반은_zod_차례로_적고_의미_검증보다_먼저다() {
        let y = "nope: 1\nproviders:\n  a:\n    zz: 1\n    baseUrl: 5\n    transport: x\n    cacheRetention: f\n    streamIdleTimeoutMs: -1.5\n    models:\n    - {id: m, bad: 1, streamIdleTimeoutMs: 1.5}\n    authHeader: y\n  b:\n    baseUrl: 1\n";
        let e = ModelRegistry::from_yaml(y, env(&[])).unwrap_err();
        let want = [
            "/providers/a/baseUrl: Invalid input: expected string, received number",
            "/providers/a/authHeader: Invalid input: expected boolean, received string",
            "/providers/a/models/0/streamIdleTimeoutMs: Invalid input: expected int, received number",
            "/providers/a/models/0: Unrecognized key: \"bad\"",
            "/providers/a/transport: Invalid input: expected \"pi-native\"",
            "/providers/a/cacheRetention: Invalid option: expected one of \"none\"|\"short\"|\"long\"",
            "/providers/a/streamIdleTimeoutMs: Invalid input: expected int, received number",
            "/providers/a: Unrecognized key: \"zz\"",
            "/providers/b/baseUrl: Invalid input: expected string, received number",
            "root: Unrecognized key: \"nope\"",
        ];
        assert_eq!(e, format!("Failed to load config file models, Schema error:\n  - {}", want.join("\n  - ")));
        // 앞 공급자의 의미 오류(baseUrl 없음)가 있어도 뒤 모델 항목의 스키마 위반이 이긴다.
        let e = ModelRegistry::from_yaml("providers:\n  p:\n    models: [{id: m}, {id: 5}]\n", env(&[])).unwrap_err();
        assert!(e.starts_with("Failed to load config file models, Schema error:"), "{e}");
    }

    #[test]
    fn 깨진_models_yml은_버리고_오류로_남긴다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        fs::create_dir_all(paths.agent_dir()).unwrap();
        fs::write(paths.models_yml(), "providers:\n  foo: [broken\n").unwrap();
        let r = ModelRegistry::load_with_env(&paths, env(&[("ANTHROPIC_API_KEY", "k")])).unwrap();
        let e = r.config_error().unwrap();
        assert!(e.starts_with("Failed to load config file models, Unexpected error: "), "{e}");
        assert!(r.find("anthropic", "claude-haiku-4-5").is_some(), "번들 모델은 그대로");
        fs::write(paths.models_yml(), "providers:\n  p:\n    models: [{id: m}]\n").unwrap();
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert!(r.config_error().unwrap().contains("Validate(models) error: Provider p:"));
        assert!(r.all().iter().all(|m| m.provider != "p"));
        fs::write(paths.models_yml(), YAML).unwrap();
        assert_eq!(ModelRegistry::load_with_env(&paths, env(&[])).unwrap().config_error(), None);
    }

    #[test]
    fn models_yml이_없으면_빈_레지스트리이고_있으면_읽는다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert!(r.all().is_empty());
        assert_eq!(r.resolve("x").unwrap_err(), "No models available. Check your installation or add models to models.json.");
        fs::create_dir_all(paths.agent_dir()).unwrap();
        fs::write(paths.models_yml(), YAML).unwrap();
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert_eq!(r.all().len(), 6);
    }

    #[test]
    fn 선택자_해석_정확_부분_접미_glob() {
        let r = registry();
        let (m, e) = r.resolve("my-provider/some-model-id").unwrap();
        assert_eq!((m.id.as_str(), e), ("some-model-id", None));
        let (m, e) = r.resolve("my-provider/some-model-id:high").unwrap();
        assert_eq!((m.id.as_str(), e), ("some-model-id", Some(Effort::High)));
        let (m, e) = r.resolve("MY-PROVIDER/SOME-MODEL-ID:xhigh").unwrap();
        assert_eq!((m.provider.as_str(), e), ("my-provider", Some(Effort::Xhigh)));
        // 부분 일치
        assert_eq!(r.resolve("some-model").unwrap().0.id, "some-model-id");
        let (m, e) = r.resolve("plain:low").unwrap();
        assert_eq!((m.id.as_str(), e), ("plain-model", Some(Effort::Low)));
        // 별칭(날짜 접미 없음)이 날짜 버전보다 우선, 날짜만 있으면 id 역순 최상
        assert_eq!(r.resolve("sonnet-4-5").unwrap().0.id, "claude-sonnet-4-5");
        assert_eq!(r.resolve("claude-sonnet").unwrap().0.id, "claude-sonnet-4-5");
        assert_eq!(r.resolve("sonnet-4-6").unwrap().0.id, "claude-sonnet-4-6-20260101");
        // off/inherit/잘못된 접미는 수준 없음
        assert_eq!(r.resolve("plain-model:off").unwrap().1, None);
        assert_eq!(r.resolve("plain-model:bogus").unwrap().1, None);
        // glob
        assert_eq!(r.resolve("anth/*4-6*").unwrap().0.id, "claude-sonnet-4-6-20260101");
    }

    #[test]
    fn 선택자_오류_문구() {
        let r = registry();
        assert_eq!(r.resolve("nope-model").unwrap_err(), "Model \"nope-model\" not found. Use --list-models to see available models.");
        assert_eq!(
            r.resolve("ghost/x").unwrap_err(),
            "Unknown provider \"ghost\". Use --list-models to see available providers/models."
        );
        assert_eq!(
            r.resolve("anth/zzz").unwrap_err(),
            "Model \"anth/zzz\" not found. Use --list-models to see available models.",
            "provider 핀은 다른 provider로 넘어가지 않는다"
        );
        assert!(r.resolve("zz:high/plain").is_err(), "콜론이 슬래시보다 앞서면 실패");
    }

    #[test]
    fn dotenv는_프로젝트가_아닌_에이전트_홈_파일만_읽는다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        fs::create_dir_all(paths.agent_dir()).unwrap();
        fs::write(paths.agent_env_file(), "# c\nexport A_KEY=\"agent\"\nB_KEY='b'\n").unwrap();
        fs::write(paths.home_env_file(), "A_KEY=home\nC_KEY=c\n").unwrap();
        let e = CredentialEnv::from_paths(&paths);
        assert_eq!(e.get("A_KEY").as_deref(), Some("agent"));
        assert_eq!(e.get("B_KEY").as_deref(), Some("b"));
        assert_eq!(e.get("C_KEY").as_deref(), Some("c"));
        assert_eq!(e.get("GJC_SESSION_NO_SUCH_ENV_VAR"), None);
    }

    // ───── 번들 카탈로그 가용성 ─────

    fn 시험_경로(yml: Option<&str>, config: Option<&str>) -> (tempfile::TempDir, Paths) {
        let d = tempfile::tempdir().unwrap();
        let agent = d.path().join("cfg").join("agent");
        fs::create_dir_all(&agent).unwrap();
        if let Some(y) = yml {
            fs::write(agent.join("models.yml"), y).unwrap();
        }
        if let Some(c) = config {
            fs::write(agent.join("config.yml"), c).unwrap();
        }
        let paths = Paths::with_agent_dir(&agent);
        (d, paths)
    }

    fn sqlite3(db: &std::path::Path, sql: &str) -> bool {
        Command::new("sqlite3").arg(db).arg(sql).status().map(|s| s.success()).unwrap_or(false)
    }

    #[test]
    fn 자격이_없으면_번들_모델은_하나도_가용하지_않다() {
        let (_d, paths) = 시험_경로(None, None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert!(r.all().is_empty() && r.listing().is_empty());
        assert!(r.resolve("claude-sonnet-4-6").is_err());
    }

    #[test]
    fn 환경변수_키가_있는_provider의_번들_모델만_가용하다() {
        let (_d, paths) = 시험_경로(None, None);
        let r = ModelRegistry::load_with_env(&paths, env(&[("ANTHROPIC_API_KEY", "k")])).unwrap();
        assert!(r.all().iter().all(|m| m.provider == "anthropic"));
        let (m, _) = r.resolve("anthropic/claude-sonnet-4-6").unwrap();
        assert_eq!((m.context_window, m.max_tokens), (1_000_000, 128_000));
        assert_eq!(r.api_key(&m).as_deref(), Some("k"));
        // bedrock은 `AWS_BEARER_TOKEN_BEDROCK`만 있어도 가용하고, 해석 가능한 모델로 들어온다.
        let r2 = ModelRegistry::load_with_env(&paths, env(&[("AWS_BEARER_TOKEN_BEDROCK", "t")])).unwrap();
        assert!(!r2.all().is_empty() && r2.all().iter().all(|m| m.provider == "amazon-bedrock" && m.api == Api::BedrockConverseStream));
        assert!(r2.listing().iter().any(|m| m.provider == "amazon-bedrock"));
    }

    #[test]
    fn vertex는_adc_파일과_프로젝트와_위치가_모두_있어야_가용하다() {
        let (d, paths) = 시험_경로(None, None);
        let adc = d.path().join("adc.json");
        std::fs::write(&adc, "{}").unwrap();
        let path = adc.to_str().unwrap().to_string();
        let with = |pairs: &[(&str, &str)]| {
            let r = ModelRegistry::load_with_env(&paths, env(pairs)).unwrap();
            r.all().iter().any(|m| m.provider == "google-vertex")
        };
        assert!(!with(&[]));
        assert!(!with(&[("GOOGLE_APPLICATION_CREDENTIALS", &path), ("GOOGLE_CLOUD_PROJECT", "p")]), "위치가 없으면 쓸 수 없다");
        assert!(with(&[("GOOGLE_APPLICATION_CREDENTIALS", &path), ("GCLOUD_PROJECT", "p"), ("GOOGLE_CLOUD_LOCATION", "us-central1")]));
        assert!(with(&[("GOOGLE_CLOUD_API_KEY", "k")]));
        let r = ModelRegistry::load_with_env(&paths, env(&[("GOOGLE_APPLICATION_CREDENTIALS", &path), ("GOOGLE_CLOUD_PROJECT", "p"), ("GOOGLE_CLOUD_LOCATION", "global")])).unwrap();
        let m = r.all().iter().find(|m| m.provider == "google-vertex").unwrap().clone();
        assert_eq!(r.api_key(&m).as_deref(), Some("<authenticated>"));
    }

    #[test]
    fn models_yml의_같은_모델이_번들을_이긴다() {
        let yaml = "providers:\n  anthropic:\n    baseUrl: http://h\n    apiKey: lit\n    api: anthropic-messages\n    models:\n      - {id: claude-sonnet-4-6, name: Mine, contextWindow: 1234, maxTokens: 12}\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        // models.yml에 apiKey가 있는 provider는 가용하므로 번들의 나머지 모델도 들어온다.
        let mine: Vec<_> = r.all().iter().filter(|m| m.provider == "anthropic" && m.id == "claude-sonnet-4-6").collect();
        assert_eq!(mine.len(), 1);
        assert_eq!((mine[0].name.as_str(), mine[0].context_window), ("Mine", 1234));
        assert!(r.find("anthropic", "claude-opus-4-6").is_some());
        assert_eq!(r.listing().iter().filter(|m| m.id == "claude-sonnet-4-6" && m.provider == "anthropic").count(), 1);
    }

    #[test]
    fn 공급자_재정의는_번들_모델의_주소와_헤더와_compat을_바꾼다() {
        // 원본 `#loadCustomModels`(4159): `models` 없이 `baseUrl`·`headers`·`apiKey`·`compat`만 있어도 공급자 재정의다.
        let yaml = "providers:\n  anthropic:\n    baseUrl: http://127.0.0.1:9\n    apiKey: lit\n    headers: { X-Pv: pv }\n    compat: { mark: true }\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        let m = r.find("anthropic", "claude-haiku-4-5").unwrap();
        assert_eq!(m.base_url, "http://127.0.0.1:9");
        assert_eq!(m.headers.get("X-Pv").map(String::as_str), Some("pv"));
        assert_eq!(m.compat.get("mark"), Some(&Value::Bool(true)));
        // 헤더·compat은 번들 모델의 값 위에 겹친다(공급자 재정의가 이긴다).
        let merged = r.host_listing().into_iter().find(|l| l.provider == "anthropic" && l.id == "claude-haiku-4-5").unwrap();
        assert_eq!(merged.model.as_ref().unwrap().base_url, "http://127.0.0.1:9");
    }
    #[test]
    fn env_base_url은_yml_없는_번들_공급자도_바꾸고_yml이_이긴다() {
        // 원본 `#resolveProviderOverride`(6197): yml `baseUrl` > `<NAME>_BASE_URL` 환경 > 번들 주소.
        let (_d, paths) = 시험_경로(None, None);
        let r = ModelRegistry::load_with_env(&paths, env(&[("ANTHROPIC_API_KEY", "k"), ("ANTHROPIC_BASE_URL", "http://env-host")])).unwrap();
        assert_eq!(r.find("anthropic", "claude-haiku-4-5").unwrap().base_url, "http://env-host");
        let yaml = "providers:\n  anthropic:\n    baseUrl: http://yml-host\n    apiKey: lit\n";
        let (_d2, paths2) = 시험_경로(Some(yaml), None);
        let r2 = ModelRegistry::load_with_env(&paths2, env(&[("ANTHROPIC_BASE_URL", "http://env-host")])).unwrap();
        assert_eq!(r2.find("anthropic", "claude-haiku-4-5").unwrap().base_url, "http://yml-host");
        // 환경이 헤더·compat만 적은 yml 재정의에도 주소를 얹는다.
        let yaml3 = "providers:\n  anthropic:\n    apiKey: lit\n    headers: { X-Pv: pv }\n";
        let (_d3, paths3) = 시험_경로(Some(yaml3), None);
        let r3 = ModelRegistry::load_with_env(&paths3, env(&[("ANTHROPIC_BASE_URL", "http://env-host")])).unwrap();
        let m3 = r3.find("anthropic", "claude-haiku-4-5").unwrap();
        assert_eq!((m3.base_url.as_str(), m3.headers.get("X-Pv").map(String::as_str)), ("http://env-host", Some("pv")));
    }
    #[test]
    fn 번들_id를_덮는_정적_모델은_안_적은_필드를_번들에서_물려받는다() {
        // 원본 `#mergeCustomModels`(3744): name·reasoning·thinking·input·cost·contextWindow·maxTokens는 `??` 기존 값.
        let yaml = "providers:\n  anthropic:\n    baseUrl: http://h\n    apiKey: lit\n    api: anthropic-messages\n    models:\n      - {id: claude-haiku-4-5}\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        let m = r.find("anthropic", "claude-haiku-4-5").unwrap();
        assert_eq!(m.context_window, 200_000, "안 적은 contextWindow는 번들 값(기본값 128K가 아니다)");
        assert_eq!(m.max_tokens, 64_000);
        assert_eq!(m.name, "Anthropic Haiku 4.5 (latest)");
        assert!(m.reasoning && m.supports_images(), "reasoning·input도 상속");
        assert!(m.thinking.is_some(), "thinking도 상속(원본은 번들 thinking을 되살린 뒤 enrich)");
        assert_eq!((m.base_url.as_str(), m.api), ("http://h", Api::AnthropicMessages));
        assert!(!m.is_oauth, "덮인 번들 자리는 `isOAuth`도 번들 값을 계승한다(원본 `#mergeCustomModels`)");
        // 목록 표현도 상속된 값이다.
        let lm = r.listing().into_iter().find(|l| l.provider == "anthropic" && l.id == "claude-haiku-4-5").unwrap();
        assert_eq!((lm.context_window, lm.max_tokens, lm.images), (200_000, 64_000, true));
        // 직접 적은 필드는 정적이 이긴다.
        let yaml2 = "providers:\n  anthropic:\n    baseUrl: http://h\n    apiKey: lit\n    api: anthropic-messages\n    models:\n      - {id: claude-haiku-4-5, contextWindow: 1234, input: [text]}\n";
        let (_d2, paths2) = 시험_경로(Some(yaml2), None);
        let m2 = ModelRegistry::load_with_env(&paths2, env(&[])).unwrap().find("anthropic", "claude-haiku-4-5").unwrap().clone();
        assert_eq!((m2.context_window, m2.supports_images()), (1234, false));
    }
    #[test]
    fn auth를_적은_anthropic_정적_모델은_oauth_형태가_아니다() {
        for auth in ["apiKey", "none"] {
            let yaml = format!("providers:\n  hub:\n    baseUrl: http://h\n    auth: {auth}\n    apiKey: k\n    api: anthropic-messages\n    models: [{{id: m}}]\n");
            let (_d, paths) = 시험_경로(Some(&yaml), None);
            let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
            assert!(!r.find("hub", "m").unwrap().is_oauth, "auth: {auth}이면 OAuth 형태가 아니다");
        }
        // `auth`를 안 적은 anthropic-messages 정적 모델은 OAuth 요청 형태다(원본 `resolveCustomModelIsOAuth`).
        let yaml = "providers:\n  hub:\n    baseUrl: http://h\n    apiKey: k\n    api: anthropic-messages\n    models: [{id: m}]\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert!(r.find("hub", "m").unwrap().is_oauth);
        let yaml = "providers:\n  hub:\n    baseUrl: http://h\n    auth: oauth\n    apiKeyEnv: K\n    api: anthropic-messages\n    models: [{id: m}]\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[("K", "k")])).unwrap();
        assert!(r.find("hub", "m").unwrap().is_oauth);
    }

    #[test]
    fn model_overrides는_번들_모델도_덮는다() {
        let yaml = "providers:\n  anthropic:\n    apiKey: lit\n    modelOverrides:\n      claude-sonnet-4-5:\n        name: Mine\n        contextWindow: 12345\n        maxTokens: 777\n        input: [text]\n        cost: { input: 9 }\n      nope-id:\n        name: Nobody\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        let m = r.find("anthropic", "claude-sonnet-4-5").unwrap();
        assert_eq!((m.name.as_str(), m.context_window, m.max_tokens), ("Mine", 12345, 777));
        assert!(m.max_tokens_configured && !m.supports_images());
        assert_eq!(m.cost.input, 9.0);
        assert!(m.cost.output > 0.0, "cost 필드는 하나씩 머지된다");
        // 목록 표현도 같은 값이다.
        let lm = r.listing().into_iter().find(|l| l.provider == "anthropic" && l.id == "claude-sonnet-4-5").unwrap();
        assert_eq!((lm.name.as_str(), lm.context_window, lm.max_tokens, lm.images), ("Mine", 12345, 777, false));
        // 없는 id의 덮어쓰기는 무시되고 다른 모델은 그대로다.
        assert!(r.all().iter().all(|x| x.name != "Nobody"));
        let other = r.find("anthropic", "claude-opus-4-6").unwrap();
        assert_eq!(other.context_window, catalog::bundled().iter().find(|b| b.provider == "anthropic" && b.id == "claude-opus-4-6").unwrap().context_window);
    }

    #[test]
    fn model_overrides_키는_공급자와_모델_id_모두_소문자로_맞춘다() {
        // 공급자 이름이 설정과 다르면(대소문자) 번들 공급자에도 같은 덮어쓰기가 걸린다.
        let yaml = "providers:\n  Anthropic:\n    apiKey: lit\n    modelOverrides:\n      Claude-Sonnet-4-5: { contextWindow: 1111 }\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[("ANTHROPIC_API_KEY", "k")])).unwrap();
        assert_eq!(r.find("anthropic", "claude-sonnet-4-5").unwrap().context_window, 1111);
    }

    #[test]
    fn model_overrides는_정적_모델에도_적용된다() {
        let yaml = "providers:\n  hub:\n    baseUrl: http://h\n    apiKey: lit\n    api: openai-responses\n    modelOverrides:\n      m: { name: Overridden, contextWindow: 999, maxTokens: 42, wireModelId: wire-m }\n      n: { reasoning: false }\n    models:\n      - { id: m, reasoning: true }\n      - { id: n, reasoning: true }\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        let m = r.find("hub", "m").unwrap();
        assert_eq!((m.name.as_str(), m.context_window, m.max_tokens, m.wire_model_id.as_deref()), ("Overridden", 999, 42, Some("wire-m")));
        assert!(m.max_tokens_configured);
        let n = r.find("hub", "n").unwrap();
        assert!(!n.reasoning && n.thinking.is_none(), "reasoning을 끄면 thinking도 사라진다");
        // thinking 덮어쓰기는 finalize에서 단계를 정한다.
        let yaml2 = "providers:\n  hub:\n    baseUrl: http://h\n    apiKey: lit\n    api: anthropic-messages\n    modelOverrides:\n      m: { thinking: { mode: effort, minLevel: low, maxLevel: high, defaultLevel: high } }\n    models:\n      - { id: m, reasoning: true }\n";
        let (_d2, paths2) = 시험_경로(Some(yaml2), None);
        let r2 = ModelRegistry::load_with_env(&paths2, env(&[])).unwrap();
        let t = r2.find("hub", "m").unwrap().thinking.clone().unwrap();
        assert_eq!((t.levels, t.default_level.as_deref()), (vec!["low".to_string(), "medium".to_string(), "high".to_string()], Some("high")));
    }

    #[test]
    fn context_promotion_target은_모델_선언과_model_overrides에서_온다() {
        let yaml = "providers:\n  hub:\n    baseUrl: http://h\n    apiKey: lit\n    api: anthropic-messages\n    modelOverrides:\n      n: { contextPromotionTarget: hub/big }\n    models:\n      - { id: m, contextPromotionTarget: big }\n      - { id: n }\n      - { id: o }\n      - { id: big, contextWindow: 1000000 }\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        let target = |id: &str| r.find("hub", id).unwrap().context_promotion_target.clone();
        assert_eq!((target("m").as_deref(), target("n").as_deref(), target("o")), (Some("big"), Some("hub/big"), None));
    }

    #[test]
    fn gpt_5_4는_정책_위에_덮어쓰기가_머지된다() {
        // 번들 openai/gpt-5.4는 정책상 1M이다. 덮어쓰기가 contextWindow를 주면 그 값, 아니면 1M을 지킨다.
        let yaml = "providers:\n  openai:\n    apiKey: lit\n    modelOverrides:\n      gpt-5.4: { name: MyGpt, maxTokens: 555 }\n";
        let (_d, paths) = 시험_경로(Some(yaml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        let m = r.find("openai", "gpt-5.4").unwrap();
        assert_eq!((m.name.as_str(), m.context_window, m.max_tokens), ("MyGpt", 1_000_000, 555));
        let yaml2 = yaml.replace("maxTokens: 555", "maxTokens: 555, contextWindow: 500000");
        let (_d2, paths2) = 시험_경로(Some(&yaml2), None);
        let r2 = ModelRegistry::load_with_env(&paths2, env(&[])).unwrap();
        assert_eq!(r2.find("openai", "gpt-5.4").unwrap().context_window, 500_000);
    }
    #[test]
    fn disabled_providers_설정은_번들_모델을_거른다() {
        let (_d, paths) = 시험_경로(None, Some("disabledProviders:\n  - anthropic\n"));
        let r = ModelRegistry::load_with_env(&paths, env(&[("ANTHROPIC_API_KEY", "k"), ("GROQ_API_KEY", "k")])).unwrap();
        assert!(r.all().iter().all(|m| m.provider != "anthropic") && r.all().iter().any(|m| m.provider == "groq"));
        // 목록 명령은 settings를 읽지 않는다(원본이 Settings.init 전에 레지스트리를 만든다).
        let l = ModelRegistry::load_inner(&paths, env(&[("ANTHROPIC_API_KEY", "k")]), false).unwrap();
        assert!(l.all().iter().any(|m| m.provider == "anthropic"));
    }

    #[test]
    fn agent_db의_저장_자격이_가용성과_키를_준다() {
        let (_d, paths) = 시험_경로(None, None);
        let sql = "CREATE TABLE auth_credentials(id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT, identity_key TEXT, revision INTEGER, created_at INTEGER, updated_at INTEGER); \
                   INSERT INTO auth_credentials(provider,credential_type,data,disabled_cause) VALUES('groq','api_key','{\"type\":\"api_key\",\"key\":\"stored-key\"}',NULL),('mistral','api_key','{\"type\":\"api_key\",\"key\":\"x\"}','expired'),('openai-codex','oauth','{\"type\":\"oauth\"}',NULL);";
        if !sqlite3(&paths.agent_db(), sql) {
            return; // sqlite3 실행 파일이 없는 환경
        }
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert!(r.all().iter().any(|m| m.provider == "groq"));
        assert!(r.all().iter().all(|m| m.provider != "mistral"), "비활성 행은 자격이 아니다");
        let groq = r.all().iter().find(|m| m.provider == "groq").unwrap().clone();
        assert_eq!(r.api_key(&groq).as_deref(), Some("stored-key"));
        // OAuth만 있는 provider는 명시 순서에 없으면 OAuth 대역(n), 나머지는 n+1.
        assert_eq!((r.provider_rank("openai-codex"), r.provider_rank("groq")), (0, 1));
    }

    #[test]
    fn 쓸_수_있는_공급자는_자격_있는_것만_바이트_순으로_낸다() {
        let yml = "providers:\n  zed:\n    baseUrl: http://x/v1\n    apiKey: k\n    api: openai-completions\n    models: [{id: a}]\n  open:\n    baseUrl: http://y/v1\n    auth: none\n    api: openai-completions\n    models: [{id: b}]\n  noenv:\n    baseUrl: http://z/v1\n    apiKeyEnv: NOPE_KEY\n    api: openai-completions\n    models: [{id: c}]\n";
        let (_d, paths) = 시험_경로(Some(yml), Some("disabledProviders:\n  - groq\n"));
        let r = ModelRegistry::load_with_env(&paths, env(&[("GROQ_API_KEY", "k"), ("ANTHROPIC_API_KEY", "k")])).unwrap();
        let active = r.active_providers();
        let names: Vec<&str> = active.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["anthropic", "open", "zed"], "끈 공급자·자격 없는 공급자는 빠지고 바이트 순서");
        assert_eq!(active.iter().map(|(_, k)| *k).collect::<Vec<_>>(), ["credential", "credentialless", "credential"]);
    }

    #[test]
    fn 닿지_않는_로컬_서버는_모델을_더하지_않는다() {
        let (_d, paths) = 시험_경로(None, None);
        let mut r = ModelRegistry::load_with_env(&paths, env(&[("LLAMA_CPP_BASE_URL", "http://127.0.0.1:1"), ("OLLAMA_BASE_URL", "http://127.0.0.1:1"), ("LM_STUDIO_BASE_URL", "http://127.0.0.1:1/v1"), ("OMLX_BASE_URL", "http://127.0.0.1:1/v1"), ("RAPID_MLX_BASE_URL", "http://127.0.0.1:1/v1")])).unwrap();
        r.discover_local();
        assert!(r.all().iter().all(|m| !IMPLICIT_LOCAL_PROVIDERS.contains(&m.provider.as_str())), "닿지 않는 로컬 서버에서는 아무것도 더하지 않는다");
    }

    #[test]
    fn 암묵_공급자는_models_yml이나_끈_목록이면_건너뛴다() {
        let (_d0, paths0) = 시험_경로(None, None);
        let r0 = ModelRegistry::load_with_env(&paths0, env(&[])).unwrap();
        assert_eq!(r0.implicit_inputs().len(), 5);
        let yml = "providers:\n  ollama:\n    baseUrl: http://x\n    api: openai-responses\n    apiKey: k\n    models: [{id: m}]\n";
        let (_d, paths) = 시험_경로(Some(yml), None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert_eq!(r.implicit_inputs().len(), 4, "models.yml의 ollama는 건너뛴다");
        let (_d2, paths2) = 시험_경로(None, Some("disabledProviders:\n  - llama.cpp\n"));
        let r2 = ModelRegistry::load_with_env(&paths2, env(&[])).unwrap();
        assert_eq!(r2.implicit_inputs().len(), 4, "끈 공급자는 건너뛴다");
        // env 주소는 그대로 discovery 입력에 반영된다.
        let (_d3, paths3) = 시험_경로(None, None);
        let r3 = ModelRegistry::load_with_env(&paths3, env(&[("LLAMA_CPP_BASE_URL", "http://127.0.0.1:9/p/")])).unwrap();
        let l = r3.implicit_inputs().into_iter().find(|i| i.provider == "llama.cpp").unwrap();
        assert_eq!(l.base_url, "http://127.0.0.1:9/p");
    }
    #[test]
    fn grok_build_모델은_확장_등록_그대로다() {
        let all = grok_build_models(&env(&[]));
        let ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["grok-composer-2.5-fast", "grok-build", "grok-4.3", "grok-4.6", "grok-4.5", "grok-4.20-0309-reasoning", "grok-4.20-0309-non-reasoning", "grok-4.20-multi-agent-0309"]);
        let get = |id: &str| all.iter().find(|m| m.id == id).unwrap().model.clone().unwrap();
        let build = get("grok-build");
        assert_eq!((build.api, build.provider.as_str(), build.base_url.as_str(), build.max_tokens), (Api::GrokCliResponses, "grok-build", "https://cli-chat-proxy.grok.com/v1", 30_000));
        assert_eq!(build.thinking.as_ref().unwrap().levels.join(","), "low,medium,high,xhigh");
        assert!(build.compat.is_null());
        let g45 = get("grok-4.5");
        assert_eq!(g45.thinking.as_ref().unwrap().levels.join(","), "low,medium,high");
        assert_eq!(g45.compat["supportsReasoningEffort"], serde_json::json!(true));
        assert!(get("grok-composer-2.5-fast").thinking.is_none() && !get("grok-composer-2.5-fast").reasoning);
        // 안전하지 않은 주소 재정의는 무시하고, 옵트인이 있으면 따른다.
        let ignored = grok_build_models(&env(&[("GJC_GROK_CLI_BASE_URL", "http://127.0.0.1:9/v1")]));
        assert_eq!(ignored[0].model.as_ref().unwrap().base_url, "https://cli-chat-proxy.grok.com/v1");
        let allowed = grok_build_models(&env(&[("GJC_GROK_CLI_BASE_URL", "http://127.0.0.1:9/v1/"), ("GJC_GROK_CLI_ALLOW_UNSAFE_BASE_URL", "1")]));
        assert_eq!(allowed[0].model.as_ref().unwrap().base_url, "http://127.0.0.1:9/v1");
    }

    #[test]
    fn grok_build은_환경변수_우회가_있을_때만_쓸_수_있고_호스트_목록에는_마지막에_나온다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        assert!(r.find("grok-build", "grok-build").is_none());
        assert_eq!(r.host_listing().last().map(|m| (m.provider.as_str(), m.id.as_str())), Some(("grok-build", "grok-4.20-multi-agent-0309")));
        let r = ModelRegistry::load_with_env(&paths, env(&[("GROK_CLI_OAUTH_TOKEN", "tok")])).unwrap();
        let m = r.find("grok-build", "grok-build").expect("우회 토큰이 있으면 모델이 열린다").clone();
        assert_eq!(r.api_key(&m).as_deref(), Some("tok"));
        assert!(r.listing().iter().any(|l| l.provider == "grok-build" && l.id == "grok-4.6"));
    }

    #[test]
    fn 새로_고친_공급자_모델은_제자리에서_바꾸고_로컬_모델은_중복을_건너뛴다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join(".gjc").join("agent"));
        let mut r = ModelRegistry::load_with_env(&paths, env(&[("ANTHROPIC_API_KEY", "x")])).unwrap();
        let pos = r.bundled_listing.iter().position(|l| l.provider == "anthropic" && l.id == "claude-sonnet-4-5").expect("번들 항목");
        let n = r.bundled_listing.len();
        let mut fresh = r.bundled_listing[pos].clone();
        fresh.context_window = 200_000;
        fresh.max_tokens = crate::model_manager::UNK_MAX_TOKENS as u64;
        let old_max = fresh.max_tokens;
        let mut local = fresh.clone();
        local.provider = "ollama".into();
        local.context_window = 5;
        r.add_discovered(vec![fresh, local.clone(), local]);
        // 같은 자리에서 바뀌고(UNK 출력 한도는 기존 값 유지), 길이는 로컬 하나만 늘어난다.
        assert_eq!(r.bundled_listing[pos].context_window, 200_000);
        assert_ne!(r.bundled_listing[pos].max_tokens, old_max);
        assert_eq!(r.bundled_listing.len(), n + 1);
        assert_eq!(r.find("anthropic", "claude-sonnet-4-5").map(|m| m.context_window), Some(200_000));
    }

    #[test]
    fn 설정_공급자의_발견_모델은_정적_모델_필드가_이기고_새_모델은_더해진다() {
        let yml = "providers:\n  hub:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: k\n    api: openai-responses\n    models:\n    - id: static-one\n      name: Static One\n";
        let mut r = ModelRegistry::from_yaml(yml, env(&[])).unwrap();
        let unknown = |id: &str| {
            let mut m = r.find("hub", "static-one").unwrap().clone();
            m.id = id.into();
            m.name = id.into();
            m.api = gjc_core::Api::OpenAiCompletions;
            m.context_window = crate::model_manager::UNK_CONTEXT_WINDOW as u64;
            m.max_tokens = crate::model_manager::UNK_MAX_TOKENS as u64;
            ListedModel::from_model(&m)
        };
        let found = vec![unknown("static-one"), unknown("fresh")];
        // 새로 고침: 정적 한도를 유지하고 api·이름은 정적이 이긴다.
        r.add_discovered(found.clone());
        let s = r.find("hub", "static-one").unwrap();
        assert_eq!((s.context_window, s.max_tokens, s.name.as_str(), s.api), (128_000, 16_384, "Static One", gjc_core::Api::OpenAiResponses));
        assert_eq!(r.all().iter().filter(|m| m.id == "static-one").count(), 1);
        assert_eq!(r.find("hub", "fresh").map(|m| (m.context_window, m.api)), Some((222_222, gjc_core::Api::OpenAiCompletions)));
        // 캐시 적재(정적이 합쳐지기 전): 직접 적지 않은 한도는 캐시 값이다.
        let mut r2 = ModelRegistry::from_yaml(yml, env(&[])).unwrap();
        r2.merge_discovered(found, false);
        assert_eq!(r2.find("hub", "static-one").map(|m| (m.context_window, m.max_tokens)), Some((222_222, 8_888)));
    }

    #[test]
    fn request_transform_스키마_위반은_zod_차례로_낸다() {
        let y = "providers:\n  a:\n    baseUrl: http://x\n    zz: 1\n    yy: 2\n    requestTransform: {stripHeaders: [3], setHeaders: s, q1: 1, q2: 2, profile: p}\n    modelOverrides:\n      q: {bogus: 1, name: ''}\n      r: {thinking: {mode: zz}, requestTransform: {zz: 1, extraBody: [1]}, maxTokens: 1.5}\n";
        let e = ModelRegistry::from_yaml(y, env(&[])).unwrap_err();
        let want = [
            "/providers/a/requestTransform/profile: Invalid input: expected \"openai-proxy\"",
            "/providers/a/requestTransform/stripHeaders/0: Invalid input: expected string, received number",
            "/providers/a/requestTransform/setHeaders: Invalid input: expected record, received string",
            "/providers/a/requestTransform: Unrecognized keys: \"q1\", \"q2\"",
            "/providers/a/modelOverrides/q/name: Too small: expected string to have >=1 characters",
            "/providers/a/modelOverrides/q: Unrecognized key: \"bogus\"",
            "/providers/a/modelOverrides/r/thinking/minLevel: Invalid option: expected one of \"minimal\"|\"low\"|\"medium\"|\"high\"|\"xhigh\"|\"max\"",
            "/providers/a/modelOverrides/r/thinking/maxLevel: Invalid option: expected one of \"minimal\"|\"low\"|\"medium\"|\"high\"|\"xhigh\"|\"max\"",
            "/providers/a/modelOverrides/r/thinking/mode: Invalid option: expected one of \"effort\"|\"budget\"|\"google-level\"|\"anthropic-adaptive\"|\"anthropic-budget-effort\"",
            "/providers/a/modelOverrides/r/maxTokens: Invalid input: expected int, received number",
            "/providers/a/modelOverrides/r/requestTransform/extraBody: Invalid input: expected record, received array",
            "/providers/a/modelOverrides/r/requestTransform: Unrecognized key: \"zz\"",
            "/providers/a: Unrecognized keys: \"zz\", \"yy\"",
        ];
        assert_eq!(e, format!("Failed to load config file models, Schema error:\n  - {}", want.join("\n  - ")));
    }

    #[test]
    fn request_transform_의미_검사는_openai_두_api만_받는다() {
        let base = "providers:\n  p:\n    baseUrl: http://x\n    apiKey: k\n";
        let cases = [
            ("    api: anthropic-messages\n    requestTransform: {profile: openai-proxy}\n", "Provider p: \"requestTransform\" is only supported with openai-completions or openai-responses APIs."),
            ("    requestTransform: {profile: openai-proxy}\n", "Provider p: \"requestTransform\" requires an OpenAI-compatible \"api\" when the provider is not built in."),
            ("    requestTransform: {}\n    models: [{id: m, api: anthropic-messages}]\n", "Provider p, model m: provider \"requestTransform\" is only supported with openai-completions or openai-responses APIs."),
            ("    api: anthropic-messages\n    models: [{id: m, requestTransform: {}}]\n", "Provider p, model m: model \"requestTransform\" is only supported with openai-completions or openai-responses APIs."),
            ("    api: anthropic-messages\n    modelOverrides: {m: {requestTransform: {}}}\n", "Provider p, model m: modelOverrides \"requestTransform\" is only supported with openai-completions or openai-responses APIs."),
            ("    modelOverrides: {m: {requestTransform: {}}}\n", "Provider p: modelOverrides \"requestTransform\" requires an OpenAI-compatible \"api\" when the provider is not built in."),
            ("    api: openai-completions\n    models: [{id: m, contextWindow: -1}]\n", "Provider p, model m: invalid contextWindow"),
        ];
        for (extra, want) in cases {
            let e = ModelRegistry::from_yaml(&format!("{base}{extra}"), env(&[])).unwrap_err();
            assert_eq!(e, format!("Failed to load config file models, Validate(models) error: {want}"), "{extra}");
        }
        // models-list 발견이 id로 anthropic 계열을 고르면 재정의 api도 그것이다.
        let e = ModelRegistry::from_yaml(&format!("{base}    api: openai-completions\n    modelOverrides: {{claude-x: {{requestTransform: {{}}}}}}\n"), env(&[])).unwrap_err();
        assert!(e.ends_with("Provider p, model claude-x: modelOverrides \"requestTransform\" is only supported with openai-completions or openai-responses APIs."), "{e}");
    }

    #[test]
    fn request_transform은_공급자_모델_재정의_차례로_합친다() {
        let y = "providers:\n  p:\n    baseUrl: http://x\n    apiKey: k\n    api: openai-completions\n    requestTransform: {profile: openai-proxy, setHeaders: {a: '1', b: '2'}, extraBody: {x: 1}}\n    modelOverrides:\n      m: {requestTransform: {stripHeaders: [s], setHeaders: {b: null, c: '3'}, extraBody: {y: 2}}}\n    models:\n      - {id: m, requestTransform: {setHeaders: {a: '9'}}}\n      - {id: n}\n";
        let r = ModelRegistry::from_yaml(y, env(&[])).unwrap();
        let m = r.find("p", "m").and_then(|m| m.request_transform.clone()).expect("m");
        assert_eq!(m.profile.as_deref(), Some("openai-proxy"));
        assert_eq!(m.strip_headers, Some(vec!["s".to_string()]));
        assert_eq!(m.set_headers, Some(vec![("a".into(), Some("9".into())), ("b".into(), None), ("c".into(), Some("3".into()))]));
        assert_eq!(m.extra_body.map(Value::Object), Some(serde_json::json!({"x": 1, "y": 2})));
        let n = r.find("p", "n").and_then(|m| m.request_transform.clone()).expect("n");
        assert_eq!(n.set_headers, Some(vec![("a".into(), Some("1".into())), ("b".into(), Some("2".into()))]));
    }

    #[test]
    fn request_transform_공급자_재정의는_번들_모델에도_실린다() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(dir.path().join(".gjc").join("agent"));
        std::fs::create_dir_all(paths.agent_dir()).unwrap();
        std::fs::write(paths.agent_dir().join("models.yml"), "providers:\n  openai:\n    baseUrl: http://127.0.0.1:9/v1\n    apiKey: sk-lit\n    requestTransform: {setHeaders: {x-c: b}, extraBody: {foo: 3}}\n").unwrap();
        std::fs::write(paths.agent_dir().join("config.yml"), "startup:\n  checkUpdate: false\nretry:\n  enabled: false\n").unwrap();
        let r = ModelRegistry::load(&paths).unwrap();
        let m = r.find("openai", "gpt-4o-mini").expect("번들 모델");
        assert_eq!(m.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(m.request_transform.as_ref().and_then(|t| t.set_headers.clone()), Some(vec![("x-c".into(), Some("b".into()))]));
        // CLI 선택이 보는 전체 목록(`host_listing`)에도 실린다.
        let picked = r.resolve_cli(None, "openai/gpt-4o-mini").unwrap().0;
        assert_eq!(picked.request_transform.as_ref().and_then(|t| t.extra_body.clone()).and_then(|b| b.get("foo").cloned()), Some(serde_json::json!(3)));
    }

    #[test]
    fn credentialless_descriptor_providers_registered_on_first_load_and_respect_config() {
        let (_d, paths) = 시험_경로(None, None);
        let r = ModelRegistry::load_with_env(&paths, env(&[])).unwrap();
        for p in ["devin", "agy", "opencodex", "vllm", "sglang", "rapid-mlx"] {
            assert!(r.provider_authenticated(p), "{p} should be keyless on cold load");
        }
        // Disabled provider is excluded from keyless registration.
        let (_d2, paths2) = 시험_경로(None, Some("disabledProviders:\n  - devin\n"));
        let r2 = ModelRegistry::load_with_env(&paths2, env(&[])).unwrap();
        assert!(!r2.provider_authenticated("devin"));
        // Configured provider in models.yml keeps its own auth mode (apiKey requires creds).
        let yml = "providers:\n  devin:\n    baseUrl: http://127.0.0.1:9/v1\n    api: openai-completions\n    apiKeyEnv: MISSING_DEVIN_KEY\n    models: [{id: m}]\n";
        let (_d3, paths3) = 시험_경로(Some(yml), None);
        let r3 = ModelRegistry::load_with_env(&paths3, env(&[])).unwrap();
        assert!(!r3.provider_authenticated("devin"), "configured provider keeps its configured auth mode");
    }

    #[test]
    fn credential_store_validation_and_combinations() {
        let ok_yml = "providers:\n  hub:\n    baseUrl: https://hub.example/v1\n    credential: store\n    api: openai-completions\n    models: [{id: m}]\n";
        let reg = ModelRegistry::from_yaml(ok_yml, env(&[])).unwrap();
        assert!(reg.declares_store_credential("hub"));
        assert!(!reg.declares_store_credential("other"));

        let only_store = "providers:\n  hub:\n    credential: store\n";
        assert!(ModelRegistry::from_yaml(only_store, env(&[])).is_ok());

        let bad_cases = [
            ("apiKey: k", "cannot be combined with \"apiKey\""),
            ("apiKeyEnv: K", "cannot be combined with \"apiKeyEnv\""),
            ("auth: oauth", "cannot be combined with \"auth: oauth\""),
            ("auth: none", "cannot be combined with \"auth: none\""),
            ("api: bedrock-converse-stream", "bedrock-converse-stream"),
        ];
        for (extra, expected) in bad_cases {
            let yml = format!("providers:\n  hub:\n    baseUrl: https://hub.example/v1\n    credential: store\n    {extra}\n");
            let err = ModelRegistry::from_yaml(&yml, env(&[])).unwrap_err();
            assert!(err.contains(expected), "extra={extra} err={err}");
        }
    }

    #[test]
    fn relative_paths_are_pinned_absolute_at_registry_creation() {
        let rel = Paths::with_agent_dir(std::path::PathBuf::from("nonexistent-rel-agent-dir-for-test"));
        let r = ModelRegistry::load_with_env(&rel, env(&[])).unwrap();
        assert!(r.models_path().is_absolute(), "models_path must be pinned absolute: {:?}", r.models_path());
        assert!(r.cache_db_path().is_absolute(), "cache_db_path must be pinned absolute: {:?}", r.cache_db_path());
        assert_eq!(r.cache_db_path().file_name().and_then(|s| s.to_str()), Some("models.db"));
    }

    #[test]
    fn auth_header_renders_on_detached_request_copy_only() {
        let yml = "providers:\n  hub:\n    baseUrl: https://hub.example/v1\n    api: openai-completions\n    apiKey: sk-live\n    authHeader: true\n    models:\n      - {id: plain}\n      - {id: explicit, headers: {Authorization: 'Bearer caller-owned'}}\n";
        let r = ModelRegistry::from_yaml(yml, env(&[])).unwrap();
        let plain = r.find("hub", "plain").unwrap();
        assert!(r.renders_auth_header(plain));
        assert!(!plain.headers.contains_key("Authorization"), "shared model must remain clean");
        let req_a = r.prepare_request_model(plain, Some("tok-a"));
        let req_b = r.prepare_request_model(plain, Some("tok-b"));
        assert_eq!(req_a.headers.get("Authorization").map(String::as_str), Some("Bearer tok-a"));
        assert_eq!(req_b.headers.get("Authorization").map(String::as_str), Some("Bearer tok-b"));
        assert!(!plain.headers.contains_key("Authorization"));

        let explicit = r.find("hub", "explicit").unwrap();
        assert!(!r.renders_auth_header(explicit));
        let borrowed = r.prepare_request_model(explicit, Some("tok-a"));
        assert!(matches!(borrowed, std::borrow::Cow::Borrowed(_)));
        assert_eq!(borrowed.headers.get("Authorization").map(String::as_str), Some("Bearer caller-owned"));
    }

    #[test]
    fn has_context_window_override_and_antigravity_acp_api_work() {
        let yml = "providers:\n  agy:\n    baseUrl: https://agy.local\n    auth: none\n    api: antigravity-acp\n    modelOverrides:\n      gemini-4-neon: {contextWindow: 500000}\n    models:\n      - {id: gemini-4-neon}\n";
        let r = ModelRegistry::from_yaml(yml, env(&[])).unwrap();
        assert!(r.has_context_window_override("agy", "gemini-4-neon"));
        assert!(!r.has_context_window_override("agy", "other"));
        assert_eq!(r.find("agy", "gemini-4-neon").map(|m| m.api), Some(Api::AntigravityAcp));
    }

    #[test]
    fn offline_discovery_evidence_key_reuses_unpinned_and_skips_config_or_pin() {
        let mut r = ModelRegistry::from_yaml("", env(&[])).unwrap();
        r.stored = vec![StoredCredential {
            id: 1,
            provider: "anthropic".into(),
            kind: "api_key".into(),
            data: r#"{"type":"api_key","key":"sk-stored-1"}"#.into(),
        }];
        let rows = vec![(1, "api_key", serde_json::json!({"type": "api_key", "key": "sk-stored-1"}))];
        let ev = crate::model_manager::stored_auth_evidence("anthropic", &rows, "sk-stored-1", &|_| None, None, 0.0).unwrap();
        r.record_discovery_evidence("anthropic", Some("sk-stored-1".into()), ev, "https://api.anthropic.com".into());
        assert_eq!(r.offline_discovery_evidence_key("anthropic").as_deref(), Some("sk-stored-1"));

        // Pinning any row for the provider disables offline reuse.
        crate::auth_store::pins().lock().unwrap().insert("anthropic".into(), 1);
        assert_eq!(r.offline_discovery_evidence_key("anthropic"), None);
        crate::auth_store::pins().lock().unwrap().remove("anthropic");

        // Adding a config API key disables offline reuse.
        r.providers.insert("anthropic".into(), ProviderAuth {
            api_key: Some(Secret::new("sk-config")),
            ..Default::default()
        });
        assert_eq!(r.offline_discovery_evidence_key("anthropic"), None);
    }
}

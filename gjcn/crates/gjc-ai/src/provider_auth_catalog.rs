//! Provider Authentication Catalog (원본 `packages/ai/src/provider-auth-catalog.ts`, #8188, #8267).
//!
//! SDK, 데스크톱 앱, 터미널이 프로바이더 ID에서 추측하지 않고 등록 방법(sign-in, API key, endpoint, external, keyless)과
//! 키 검증 계약을 단일 진실 공급원에서 읽는다.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// 프로바이더 분류(원본 `ProviderCategory`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderCategory {
    Subscription,
    ApiKey,
    Cloud,
    Local,
    Gateway,
    SearchTool,
}

/// 끝점 입력 필드 유형(원본 `ProviderEndpointField["kind"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderEndpointFieldKind {
    Url,
    Text,
}

/// 끝점 입력 필드(원본 `ProviderEndpointField`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderEndpointField {
    pub id: String,
    pub label: String,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_var: Option<String>,
    pub kind: ProviderEndpointFieldKind,
}

/// OAuth / 로그인 흐름 종류(원본 `ProviderSignInMethod["kind"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderSignInKind {
    Browser,
    Device,
    KeyPage,
    EmailCode,
}

/// 로그인 수단 기술(원본 `ProviderSignInMethod`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSignInMethod {
    pub kind: ProviderSignInKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_code_fallback: Option<bool>,
}

/// API 키 등록 수단 기술(원본 `ProviderApiKeyMethod`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderApiKeyMethod {
    pub required: bool,
    pub validates: bool,
    pub env_vars: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces_sign_in: Option<bool>,
}

/// 끝점 설정 요구사항(원본 `ProviderAuthMethods["endpoint"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderEndpointSpec {
    pub fields: Vec<ProviderEndpointField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// 외부 인증 안내(원본 `ProviderAuthMethods["external"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderExternalAuth {
    pub hint: String,
}

/// 프로바이더 등록 수단 모음(원본 `ProviderAuthMethods`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAuthMethods {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<ProviderSignInMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<ProviderApiKeyMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<ProviderEndpointSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ProviderExternalAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyless: Option<bool>,
}

/// 프로바이더 인증 카탈로그 항목(원본 `ProviderAuthDescriptor`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAuthDescriptor {
    pub id: String,
    pub display_name: String,
    pub category: ProviderCategory,
    pub methods: ProviderAuthMethods,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_hidden: Option<bool>,
}

/// OAuth 프롬프트 입력 유형(원본 `OAuthPromptKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OAuthPromptKind {
    #[default]
    Secret,
    Email,
    Code,
    Url,
    Text,
}

/// 원격 API 키 검증 실패 원인(원본 `ProviderApiKeyCheckFailure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderApiKeyCheckFailure {
    Rejected,
    Unreachable,
    Timeout,
    BadResponse,
}

impl ProviderApiKeyCheckFailure {
    /// 원본 `API_KEY_CHECK_TEXT` 고정 문구(공급자 응답 본문을 절대 인용하지 않는다).
    pub fn fixed_message(self) -> &'static str {
        match self {
            Self::Rejected => "The provider rejected the API key",
            Self::Unreachable => "The provider could not be reached",
            Self::Timeout => "The API key check timed out",
            Self::BadResponse => "The provider returned an unexpected response",
        }
    }

    /// SDK `authorization-controls.ts` `keyCheckCode` 매핑.
    pub fn sdk_error_code(self) -> &'static str {
        match self {
            Self::Rejected => "invalid_key",
            Self::Unreachable => "network",
            Self::Timeout => "timeout",
            Self::BadResponse => "provider_unavailable",
        }
    }
}

/// 원격 키 검증 실패(원본 `ProviderApiKeyCheckError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.reason.fixed_message())]
pub struct ProviderApiKeyCheckError {
    pub reason: ProviderApiKeyCheckFailure,
    pub status: Option<u16>,
}

impl ProviderApiKeyCheckError {
    pub fn new(reason: ProviderApiKeyCheckFailure, status: Option<u16>) -> Self {
        Self { reason, status }
    }
}

/// 로컬 검증 오류 또는 원격 키 검증 오류를 구분하는 결과 타입.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidateProviderApiKeyError {
    /// 프로바이더에 키 검증 정의가 없음.
    #[error("{0} has no API key check")]
    UnsupportedProvider(String),
    /// 요청 헤더에 실을 수 없는 제어 문자 또는 비-Latin-1 문자 포함(#8267).
    #[error("API key contains unsupported header characters")]
    MalformedKey,
    /// 원격 엔드포인트 검증 실패.
    #[error(transparent)]
    Check(#[from] ProviderApiKeyCheckError),
}

impl ValidateProviderApiKeyError {
    /// SDK 저장 경로 오류 코드 매핑(#8267: 헤더 비호환 키는 요청 전송 전 `invalid_key`로 거부).
    pub fn sdk_error_code(&self) -> Option<&'static str> {
        match self {
            Self::MalformedKey => Some("invalid_key"),
            Self::Check(err) => Some(err.reason.sdk_error_code()),
            Self::UnsupportedProvider(_) => None,
        }
    }
}

/// `/models` 엔드포인트로 키를 검증하는 프로바이더 목록(원본 `MODELS_ENDPOINT_KEY_VALIDATIONS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelsEndpointKeyValidation {
    pub id: &'static str,
    pub provider: &'static str,
    pub models_url: &'static str,
}

pub const MODELS_ENDPOINT_KEY_VALIDATIONS: &[ModelsEndpointKeyValidation] = &[
    ModelsEndpointKeyValidation { id: "bizrouter", provider: "BizRouter", models_url: "https://api.bizrouter.ai/v1/models" },
    ModelsEndpointKeyValidation { id: "deepinfra", provider: "DeepInfra", models_url: "https://api.deepinfra.com/v1/openai/models" },
    ModelsEndpointKeyValidation { id: "deepseek", provider: "deepseek", models_url: "https://api.deepseek.com/v1/models" },
    ModelsEndpointKeyValidation { id: "fireworks", provider: "Fireworks", models_url: "https://api.fireworks.ai/inference/v1/models" },
    ModelsEndpointKeyValidation { id: "fugu", provider: "Sakana Fugu", models_url: "https://api.sakana.ai/v1/models" },
    ModelsEndpointKeyValidation { id: "nanogpt", provider: "NanoGPT", models_url: "https://nano-gpt.com/api/v1/models" },
    ModelsEndpointKeyValidation { id: "opengateway", provider: "OpenGateway by Sionic AI", models_url: "https://apis.opengateway.ai/v1/models" },
    ModelsEndpointKeyValidation { id: "synthetic", provider: "Synthetic", models_url: "https://api.synthetic.new/openai/v1/models" },
    ModelsEndpointKeyValidation { id: "zenmux", provider: "ZenMux", models_url: "https://zenmux.ai/api/v1/models" },
];

pub fn find_models_endpoint_validation(provider: &str) -> Option<&'static ModelsEndpointKeyValidation> {
    MODELS_ENDPOINT_KEY_VALIDATIONS.iter().find(|v| v.id == provider)
}

/// 원본 `listEnvApiKeyNames(provider)` (`packages/ai/src/stream.ts`):
/// 런타임 `getEnvApiKey`가 읽는 환경변수 이름들을 우선순위 순으로 정적으로 반환한다.
pub fn list_env_api_key_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "alibaba-token-plan" => &["ALIBABA_TOKEN_PLAN_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "google" => &["GEMINI_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "cerebras" => &["CEREBRAS_API_KEY"],
        "xai" => &["XAI_API_KEY"],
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

/// 원본 `extractStructuredApiKeyToken`(`auth-storage.ts:64`):
/// JSON 형태 구조화 키(`{"token":"..."}`)에서 `token` 문자열을 추출한다.
pub fn extract_structured_api_key_token(api_key: &str) -> Option<String> {
    if !api_key.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(api_key).ok()?;
    parsed.get("token").and_then(Value::as_str).map(str::to_string)
}

/// 원본 `requestCanCarryKey`(#8267):
/// HTTP `Authorization: Bearer <key>` 헤더에 실을 수 있는 키인지 판정한다.
/// - 제어 문자(`\x00-\x1f`, `\x7f-\x9f`) 금지
/// - Latin-1(`U+00FF`) 초과 문자(예: `U+200B`, 한글, `U+0100`) 금지 (Fetch ByteString 규칙과 동일)
pub fn is_header_compatible_api_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().all(|c| {
            let code = c as u32;
            code <= 0xFF && !matches!(code, 0x00..=0x1F | 0x7F..=0x9F)
        })
}

const LOOPBACK_HINT: &str = "Only loopback addresses (127.0.0.1, localhost) are accepted.";

#[derive(Clone, Copy)]
enum KeyReq {
    Required,
    Optional,
    None,
}

#[derive(Clone, Copy)]
struct StaticEndpointField {
    id: &'static str,
    label: &'static str,
    required: bool,
    placeholder: Option<&'static str>,
    env_var: Option<&'static str>,
    kind: ProviderEndpointFieldKind,
}

#[derive(Clone, Copy)]
struct StaticSpec {
    id: &'static str,
    name: &'static str,
    category: ProviderCategory,
    sign_in: Option<(ProviderSignInKind, bool)>,
    key: KeyReq,
    endpoint_fields: &'static [StaticEndpointField],
    endpoint_hint: Option<&'static str>,
    external: Option<&'static str>,
    keyless: bool,
    docs_url: Option<&'static str>,
    desktop_hidden: bool,
}

const fn base_url_field(placeholder: &'static str, env_var: Option<&'static str>) -> StaticEndpointField {
    StaticEndpointField {
        id: "baseUrl",
        label: "Base URL",
        required: false,
        placeholder: Some(placeholder),
        env_var,
        kind: ProviderEndpointFieldKind::Url,
    }
}

const fn spec(id: &'static str, name: &'static str, category: ProviderCategory) -> StaticSpec {
    StaticSpec {
        id,
        name,
        category,
        sign_in: None,
        key: KeyReq::Required,
        endpoint_fields: &[],
        endpoint_hint: None,
        external: None,
        keyless: false,
        docs_url: None,
        desktop_hidden: false,
    }
}

impl StaticSpec {
    const fn sign_in(mut self, kind: ProviderSignInKind, manual_code_fallback: bool) -> Self {
        self.sign_in = Some((kind, manual_code_fallback));
        self
    }
    const fn key(mut self, key: KeyReq) -> Self {
        self.key = key;
        self
    }
    const fn endpoint(mut self, fields: &'static [StaticEndpointField], hint: Option<&'static str>) -> Self {
        self.endpoint_fields = fields;
        self.endpoint_hint = hint;
        self
    }
    const fn external(mut self, hint: &'static str) -> Self {
        self.external = Some(hint);
        self
    }
    const fn keyless(mut self) -> Self {
        self.keyless = true;
        self
    }
    const fn docs(mut self, url: &'static str) -> Self {
        self.docs_url = Some(url);
        self
    }
    const fn desktop_hidden(mut self) -> Self {
        self.desktop_hidden = true;
        self
    }
}

const CF_FIELDS: &[StaticEndpointField] = &[
    StaticEndpointField { id: "accountId", label: "Account ID", required: true, placeholder: None, env_var: None, kind: ProviderEndpointFieldKind::Text },
    StaticEndpointField { id: "gatewayId", label: "Gateway ID", required: true, placeholder: None, env_var: None, kind: ProviderEndpointFieldKind::Text },
];
const LITELLM_FIELDS: &[StaticEndpointField] = &[base_url_field("http://localhost:4000/v1", None)];
const AZURE_FIELDS: &[StaticEndpointField] = &[
    StaticEndpointField {
        id: "resourceName",
        label: "Resource name",
        required: false,
        placeholder: Some("my-resource"),
        env_var: Some("AZURE_OPENAI_RESOURCE_NAME"),
        kind: ProviderEndpointFieldKind::Text,
    },
    base_url_field("https://<resource>.openai.azure.com/openai/v1", Some("AZURE_OPENAI_BASE_URL")),
];
const OLLAMA_FIELDS: &[StaticEndpointField] = &[base_url_field("http://127.0.0.1:11434", Some("OLLAMA_BASE_URL"))];
const LM_STUDIO_FIELDS: &[StaticEndpointField] = &[base_url_field("http://127.0.0.1:1234/v1", Some("LM_STUDIO_BASE_URL"))];
const LLAMA_CPP_FIELDS: &[StaticEndpointField] = &[base_url_field("http://127.0.0.1:8080", Some("LLAMA_CPP_BASE_URL"))];
const OMLX_FIELDS: &[StaticEndpointField] = &[base_url_field("http://127.0.0.1:8080/v1", Some("OMLX_BASE_URL"))];
const RAPID_MLX_FIELDS: &[StaticEndpointField] = &[base_url_field("http://localhost:8000/v1", Some("RAPID_MLX_BASE_URL"))];
const VLLM_FIELDS: &[StaticEndpointField] = &[base_url_field("http://127.0.0.1:8000/v1", None)];
const SGLANG_FIELDS: &[StaticEndpointField] = &[base_url_field("http://127.0.0.1:30000/v1", None)];

const BUILTIN_SPECS: &[StaticSpec] = &[
    // Subscriptions and plans
    spec("anthropic", "Anthropic", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::Browser, true)
        .docs("https://console.anthropic.com/settings/keys"),
    spec("openai-codex", "ChatGPT Plus/Pro (Codex)", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::Browser, true)
        .key(KeyReq::None),
    spec("openai-codex-device", "ChatGPT Plus/Pro (Codex, device code)", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::Device, false)
        .key(KeyReq::None)
        .desktop_hidden(),
    spec("github-copilot", "GitHub Copilot", ProviderCategory::Subscription).sign_in(ProviderSignInKind::Device, false),
    spec("gitlab-duo", "GitLab Duo", ProviderCategory::Subscription).sign_in(ProviderSignInKind::Browser, true),
    spec("kimi-code", "Kimi Code", ProviderCategory::Subscription).sign_in(ProviderSignInKind::Device, false),
    spec("kiro", "Kiro", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::Device, false)
        .docs("https://app.kiro.dev/settings/api-keys"),
    spec("cursor", "Cursor", ProviderCategory::Subscription).sign_in(ProviderSignInKind::Browser, false),
    spec("glm-zcode", "GLM ZCode (unofficial)", ProviderCategory::Subscription).sign_in(ProviderSignInKind::Browser, false),
    spec("firepass", "Fire Pass", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("alibaba-token-plan", "Alibaba Token Plan", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("xiaomi-token-plan-sgp", "Xiaomi Token Plan (Singapore)", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("xiaomi-token-plan-ams", "Xiaomi Token Plan (Europe)", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("xiaomi-token-plan-cn", "Xiaomi Token Plan (China)", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("minimax-code", "MiniMax Coding Plan", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("minimax-code-cn", "MiniMax Coding Plan (China)", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("zai", "Z.AI GLM Coding Plan", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("opencode-go", "OpenCode Go", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .docs("https://opencode.ai/auth"),
    spec("opencode-zen", "OpenCode Zen", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .docs("https://opencode.ai/auth"),
    spec("commandcode-goat", "Command Code GOAT", ProviderCategory::Subscription)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .docs("https://commandcode.ai/studio/#api-keys"),
    spec("qwen-portal", "Qwen Portal", ProviderCategory::Subscription).sign_in(ProviderSignInKind::KeyPage, false),
    spec("jetbrains-junie", "JetBrains AI (Junie)", ProviderCategory::Subscription).docs("https://junie.jetbrains.com/cli"),
    spec("devin", "Devin", ProviderCategory::Subscription)
        .key(KeyReq::None)
        .external("Install the Devin CLI and run `devin auth login`, then restart the app.")
        .docs("https://docs.devin.ai/cli"),
    spec("agy", "Antigravity CLI (agy)", ProviderCategory::Subscription)
        .key(KeyReq::None)
        .external("Install Google Antigravity CLI (`agy`) and sign in via `agy` or `agy acp --login`, then restart the app.")
        .docs("https://antigravity.google"),
    // API keys
    spec("openai", "OpenAI API", ProviderCategory::ApiKey).docs("https://platform.openai.com/api-keys"),
    spec("google", "Google Gemini API", ProviderCategory::ApiKey).docs("https://aistudio.google.com/apikey"),
    spec("groq", "Groq", ProviderCategory::ApiKey).docs("https://console.groq.com/keys"),
    spec("mistral", "Mistral", ProviderCategory::ApiKey).docs("https://console.mistral.ai/api-keys"),
    spec("minimax", "MiniMax API", ProviderCategory::ApiKey),
    spec("minimax-cn", "MiniMax API (China)", ProviderCategory::ApiKey),
    spec("xai", "xAI", ProviderCategory::ApiKey)
        .sign_in(ProviderSignInKind::Browser, true)
        .docs("https://console.x.ai"),
    spec("deepseek", "DeepSeek", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("deepinfra", "DeepInfra", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("cerebras", "Cerebras", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("fireworks", "Fireworks", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("fugu", "Sakana Fugu", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("huggingface", "Hugging Face", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("moonshot", "Moonshot (Kimi API)", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("nvidia", "NVIDIA", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("nanogpt", "NanoGPT", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("synthetic", "Synthetic", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("together", "Together", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("venice", "Venice", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("qianfan", "Qianfan", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("xiaomi", "Xiaomi MiMo", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("ollama-cloud", "Ollama Cloud", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    spec("opencode", "OpenCode", ProviderCategory::ApiKey),
    spec("mara", "Mara Cloud", ProviderCategory::ApiKey).sign_in(ProviderSignInKind::KeyPage, false),
    // Gateways
    spec("openrouter", "OpenRouter", ProviderCategory::Gateway)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .docs("https://openrouter.ai/keys"),
    spec("kilo", "Kilo Gateway", ProviderCategory::Gateway).sign_in(ProviderSignInKind::Device, false),
    spec("vercel-ai-gateway", "Vercel AI Gateway", ProviderCategory::Gateway).sign_in(ProviderSignInKind::KeyPage, false),
    spec("cloudflare-ai-gateway", "Cloudflare AI Gateway", ProviderCategory::Gateway)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .endpoint(CF_FIELDS, None),
    spec("litellm", "LiteLLM", ProviderCategory::Gateway)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .endpoint(LITELLM_FIELDS, None),
    spec("zenmux", "ZenMux", ProviderCategory::Gateway).sign_in(ProviderSignInKind::KeyPage, false),
    spec("bizrouter", "BizRouter", ProviderCategory::Gateway).sign_in(ProviderSignInKind::KeyPage, false),
    spec("opengateway", "OpenGateway by Sionic AI", ProviderCategory::Gateway).sign_in(ProviderSignInKind::KeyPage, false),
    // Cloud platforms
    spec("amazon-bedrock", "Amazon Bedrock", ProviderCategory::Cloud)
        .key(KeyReq::None)
        .external("Set AWS credentials (AWS_BEARER_TOKEN_BEDROCK or an AWS profile) and AWS_REGION in your shell or <agentDir>/.env, then restart the app."),
    spec("google-vertex", "Google Vertex AI", ProviderCategory::Cloud)
        .key(KeyReq::Optional)
        .external("Or use Application Default Credentials: run `gcloud auth application-default login` and set GOOGLE_CLOUD_PROJECT and GOOGLE_CLOUD_LOCATION in your shell or <agentDir>/.env, then restart the app."),
    spec("azure-openai", "Azure OpenAI", ProviderCategory::Cloud).endpoint(
        AZURE_FIELDS,
        Some("Advanced: set AZURE_OPENAI_API_VERSION or AZURE_OPENAI_DEPLOYMENT_NAME_MAP in <agentDir>/.env."),
    ),
    // Local servers
    spec("ollama", "Ollama", ProviderCategory::Local)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .key(KeyReq::Optional)
        .keyless()
        .endpoint(OLLAMA_FIELDS, None),
    spec("lm-studio", "LM Studio", ProviderCategory::Local)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .key(KeyReq::Optional)
        .keyless()
        .endpoint(LM_STUDIO_FIELDS, None),
    spec("llama.cpp", "llama.cpp", ProviderCategory::Local)
        .key(KeyReq::Optional)
        .keyless()
        .endpoint(LLAMA_CPP_FIELDS, None),
    spec("omlx", "oMLX", ProviderCategory::Local)
        .key(KeyReq::Optional)
        .keyless()
        .endpoint(OMLX_FIELDS, Some(LOOPBACK_HINT)),
    spec("rapid-mlx", "Rapid-MLX", ProviderCategory::Local)
        .key(KeyReq::Optional)
        .keyless()
        .endpoint(RAPID_MLX_FIELDS, Some(LOOPBACK_HINT)),
    spec("vllm", "vLLM", ProviderCategory::Local)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .key(KeyReq::Optional)
        .endpoint(VLLM_FIELDS, None),
    spec("sglang", "SGLang", ProviderCategory::Local)
        .sign_in(ProviderSignInKind::KeyPage, false)
        .key(KeyReq::Optional)
        .endpoint(SGLANG_FIELDS, None),
    spec("opencodex", "OpenCodex (local proxy)", ProviderCategory::Local)
        .key(KeyReq::None)
        .external("Start the OpenCodex local proxy; gjc detects it automatically."),
    // Search tools
    spec("kagi", "Kagi", ProviderCategory::SearchTool).sign_in(ProviderSignInKind::KeyPage, false),
    spec("tavily", "Tavily", ProviderCategory::SearchTool).sign_in(ProviderSignInKind::KeyPage, false),
    spec("parallel", "Parallel", ProviderCategory::SearchTool).sign_in(ProviderSignInKind::KeyPage, false),
    spec("perplexity", "Perplexity", ProviderCategory::SearchTool)
        .sign_in(ProviderSignInKind::EmailCode, false)
        .key(KeyReq::None),
];

fn to_descriptor(spec: &StaticSpec) -> ProviderAuthDescriptor {
    let mut methods = ProviderAuthMethods::default();
    if let Some((kind, manual)) = spec.sign_in {
        methods.sign_in = Some(ProviderSignInMethod {
            kind,
            manual_code_fallback: manual.then_some(true),
        });
    }
    if !matches!(spec.key, KeyReq::None) {
        let replaces_sign_in = spec
            .sign_in
            .is_some_and(|(kind, _)| kind != ProviderSignInKind::KeyPage)
            .then_some(true);
        methods.api_key = Some(ProviderApiKeyMethod {
            required: matches!(spec.key, KeyReq::Required),
            validates: find_models_endpoint_validation(spec.id).is_some(),
            env_vars: list_env_api_key_names(spec.id).iter().map(|s| (*s).to_string()).collect(),
            replaces_sign_in,
        });
    }
    if !spec.endpoint_fields.is_empty() || spec.endpoint_hint.is_some() {
        methods.endpoint = Some(ProviderEndpointSpec {
            fields: spec
                .endpoint_fields
                .iter()
                .map(|f| ProviderEndpointField {
                    id: f.id.to_string(),
                    label: f.label.to_string(),
                    required: f.required,
                    placeholder: f.placeholder.map(str::to_string),
                    env_var: f.env_var.map(str::to_string),
                    kind: f.kind,
                })
                .collect(),
            hint: spec.endpoint_hint.map(str::to_string),
        });
    }
    if let Some(hint) = spec.external {
        methods.external = Some(ProviderExternalAuth { hint: hint.to_string() });
    }
    if spec.keyless {
        methods.keyless = Some(true);
    }
    ProviderAuthDescriptor {
        id: spec.id.to_string(),
        display_name: spec.name.to_string(),
        category: spec.category,
        methods,
        docs_url: spec.docs_url.map(str::to_string),
        desktop_hidden: spec.desktop_hidden.then_some(true),
    }
}

/// 프로바이더의 인증 기술자를 반환한다(원본 `getProviderAuthDescriptor`).
/// 알 수 없는 프로바이더 ID는 API 키를 받는 프로바이더로 취급한다.
pub fn get_provider_auth_descriptor(id: &str) -> ProviderAuthDescriptor {
    if let Some(s) = BUILTIN_SPECS.iter().find(|s| s.id == id) {
        return to_descriptor(s);
    }
    ProviderAuthDescriptor {
        id: id.to_string(),
        display_name: id.to_string(),
        category: ProviderCategory::ApiKey,
        methods: ProviderAuthMethods {
            api_key: Some(ProviderApiKeyMethod {
                required: true,
                validates: false,
                env_vars: list_env_api_key_names(id).iter().map(|s| (*s).to_string()).collect(),
                replaces_sign_in: None,
            }),
            ..Default::default()
        },
        docs_url: None,
        desktop_hidden: None,
    }
}

/// 모든 내장 프로바이더 인증 기술자를 ID 오름차순으로 반환한다(원본 `listProviderAuthDescriptors`).
pub fn list_provider_auth_descriptors() -> Vec<ProviderAuthDescriptor> {
    let mut out: Vec<ProviderAuthDescriptor> = BUILTIN_SPECS.iter().map(to_descriptor).collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// 200 응답 본문이 인식 가능한 모델 목록 JSON인지 확인(원본 `isModelList`).
pub fn is_model_list_body(parsed: &Value) -> bool {
    let is_model_array = |arr: &Vec<Value>| -> bool {
        if arr.is_empty() {
            return true;
        }
        arr.iter().any(|item| {
            item.as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
    };
    match parsed {
        Value::Array(arr) => is_model_array(arr),
        Value::Object(obj) => {
            obj.get("data").and_then(Value::as_array).is_some_and(is_model_array)
                || obj.get("models").and_then(Value::as_array).is_some_and(is_model_array)
        }
        _ => false,
    }
}

const DEFAULT_VALIDATION_TIMEOUT_MS: u64 = 15_000;
const VALIDATION_BODY_LIMIT: usize = 64 * 1024;

/// 원본 `validateProviderApiKey`:
/// 내장 `/models` 검증이 등록된 프로바이더의 API 키를 검증한다.
/// 헤더 비호환 키는 요청 전송 전 `MalformedKey`로 거부한다(#8267).
pub async fn validate_provider_api_key(
    provider: &str,
    api_key: &str,
    timeout_ms: Option<u64>,
) -> Result<(), ValidateProviderApiKeyError> {
    let Some(entry) = find_models_endpoint_validation(provider) else {
        return Err(ValidateProviderApiKeyError::UnsupportedProvider(provider.to_string()));
    };
    validate_api_key_against_models_endpoint(entry.models_url, api_key, timeout_ms).await
}

/// 지정된 `/models` URL에 대해 API 키를 검증한다(단위 테스트·내부 공용).
pub async fn validate_api_key_against_models_endpoint(
    models_url: &str,
    api_key: &str,
    timeout_ms: Option<u64>,
) -> Result<(), ValidateProviderApiKeyError> {
    if !is_header_compatible_api_key(api_key) {
        return Err(ValidateProviderApiKeyError::MalformedKey);
    }
    let header_value = format!("Bearer {api_key}");
    // reqwest/http HeaderValue 검증도 요청 전송 전 경계에서 수행.
    let auth_header = reqwest::header::HeaderValue::from_bytes(header_value.as_bytes())
        .map_err(|_| ValidateProviderApiKeyError::MalformedKey)?;

    let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_VALIDATION_TIMEOUT_MS));
    let client = crate::loopback_transport::discovery_client_for_url(models_url);
    let resp = match client
        .get(models_url)
        .header(reqwest::header::AUTHORIZATION, auth_header)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(timeout)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::Timeout, None).into());
        }
        Err(_) => {
            return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::Unreachable, None).into());
        }
    };

    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::Rejected, Some(status)).into());
    }
    if !(200..300).contains(&status) {
        return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::BadResponse, Some(status)).into());
    }
    if let Some(cl) = resp.content_length()
        && cl as usize > VALIDATION_BODY_LIMIT
    {
        return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::BadResponse, Some(status)).into());
    }

    // Bounded body read (64 KiB cap)
    use futures::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let read_fut = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                if e.is_timeout() {
                    ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::Timeout, Some(status))
                } else {
                    ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::BadResponse, Some(status))
                }
            })?;
            if buf.len().saturating_add(chunk.len()) > VALIDATION_BODY_LIMIT {
                return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::BadResponse, Some(status)));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(())
    };
    tokio::time::timeout(timeout, read_fut)
        .await
        .map_err(|_| ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::Timeout, Some(status)))??;

    let parsed: Value = serde_json::from_slice(&buf)
        .map_err(|_| ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::BadResponse, Some(status)))?;
    if !is_model_list_body(&parsed) {
        return Err(ProviderApiKeyCheckError::new(ProviderApiKeyCheckFailure::BadResponse, Some(status)).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lists_sorted_and_removes_google_antigravity_gemini_cli() {
        let all = list_provider_auth_descriptors();
        assert!(!all.is_empty());
        assert!(all.windows(2).all(|w| w[0].id < w[1].id), "ID 오름차순이어야 한다");
        assert!(!all.iter().any(|d| d.id == "google-antigravity" || d.id == "google-gemini-cli"));

        let agy = get_provider_auth_descriptor("agy");
        assert_eq!(agy.category, ProviderCategory::Subscription);
        assert!(agy.methods.api_key.is_none());
        assert!(agy.methods.external.is_some());

        let anthropic = get_provider_auth_descriptor("anthropic");
        let ak = anthropic.methods.api_key.unwrap();
        assert!(ak.required);
        assert!(!ak.validates);
        assert_eq!(ak.replaces_sign_in, Some(true));
        assert_eq!(ak.env_vars, vec!["ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]);

        let deepseek = get_provider_auth_descriptor("deepseek");
        let ds_ak = deepseek.methods.api_key.unwrap();
        assert!(ds_ak.validates);
        assert_eq!(ds_ak.replaces_sign_in, None, "key-page sign-in does not set replacesSignIn");

        let rapid = get_provider_auth_descriptor("rapid-mlx");
        assert_eq!(rapid.category, ProviderCategory::Local);
        assert_eq!(rapid.methods.keyless, Some(true));
        assert_eq!(rapid.methods.api_key.unwrap().env_vars, vec!["RAPID_MLX_API_KEY"]);
    }

    #[test]
    fn header_compatible_api_key_matches_pr_8267() {
        assert!(is_header_compatible_api_key("sk-test-123"));
        assert!(is_header_compatible_api_key("sk-\u{00e9}\u{00ff}"));
        assert!(!is_header_compatible_api_key(""));
        assert!(!is_header_compatible_api_key("sk-\tbad"));
        assert!(!is_header_compatible_api_key("sk-\nbad"));
        assert!(!is_header_compatible_api_key("sk-\x7fbad"));
        assert!(!is_header_compatible_api_key("sk-\u{0085}bad"));
        assert!(!is_header_compatible_api_key("sk-\u{0100}bad"));
        assert!(!is_header_compatible_api_key("sk-\u{200b}zero-width"));
        assert!(!is_header_compatible_api_key("sk-한글키"));
    }

    #[test]
    fn model_list_body_detection() {
        assert!(is_model_list_body(&serde_json::json!({"object": "list", "data": [{"id": "m1"}]})));
        assert!(is_model_list_body(&serde_json::json!({"data": []})));
        assert!(is_model_list_body(&serde_json::json!({"models": [{"id": "m1"}]})));
        assert!(is_model_list_body(&serde_json::json!([{"id": "m1"}])));
        assert!(!is_model_list_body(&serde_json::json!({})));
        assert!(!is_model_list_body(&serde_json::json!({"data": [{"name": "no-id"}]})));
    }

    #[test]
    fn structured_api_key_token_extraction() {
        assert_eq!(extract_structured_api_key_token(r#"{"token":"tok_123","projectId":"p"}"#).as_deref(), Some("tok_123"));
        assert_eq!(extract_structured_api_key_token("sk-plain"), None);
        assert_eq!(extract_structured_api_key_token("{bad-json"), None);
    }

    #[tokio::test]
    async fn validate_key_rejects_malformed_before_network() {
        let err = validate_provider_api_key("deepseek", "sk-\u{200b}bad", Some(500)).await.unwrap_err();
        assert_eq!(err, ValidateProviderApiKeyError::MalformedKey);
        assert_eq!(err.sdk_error_code(), Some("invalid_key"));
    }

    #[tokio::test]
    async fn validate_key_against_local_mock_models_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.contains("Bearer good-key") {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 31\r\n\r\n{\"data\":[{\"id\":\"deepseek-v4\"}]}"
                } else if req.contains("Bearer bad-key") {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\n{}"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 13\r\n\r\n<html></html>"
                };
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let url = format!("http://{addr}/v1/models");
        assert!(validate_api_key_against_models_endpoint(&url, "good-key", Some(2000)).await.is_ok());
        let rej = validate_api_key_against_models_endpoint(&url, "bad-key", Some(2000)).await.unwrap_err();
        assert_eq!(rej.sdk_error_code(), Some("invalid_key"));
        let bad = validate_api_key_against_models_endpoint(&url, "portal-key", Some(2000)).await.unwrap_err();
        assert_eq!(bad.sdk_error_code(), Some("provider_unavailable"));
        srv.await.unwrap();
    }
}

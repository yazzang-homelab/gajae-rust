use crate::message::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// 이 구현이 지원하는 전송 API. 원본 `KnownApi` 13종 중 3종.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Api {
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "openai-completions")]
    OpenAiCompletions,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "bedrock-converse-stream")]
    BedrockConverseStream,
    #[serde(rename = "google-generative-ai")]
    GoogleGenerativeAi,
    #[serde(rename = "google-vertex")]
    GoogleVertex,
    #[serde(rename = "ollama-chat")]
    OllamaChat,
    #[serde(rename = "azure-openai-responses")]
    AzureOpenAiResponses,
    #[serde(rename = "openai-codex-responses")]
    OpenAiCodexResponses,
    /// 번들 확장 `grok-build`(cli-chat-proxy)의 api. 전송은 Responses와 같고 헤더·본문 정리만 다르다(`gjc-ai`의 `grok_build`).
    #[serde(rename = "grok-cli-responses")]
    GrokCliResponses,
    /// Antigravity CLI(`agy acp`) Inverted MCP Tool-Yield ACP Bridge / agent 전송 API.
    #[serde(rename = "antigravity-acp")]
    AntigravityAcp,
}

impl Api {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiCompletions => "openai-completions",
            Self::OpenAiResponses => "openai-responses",
            Self::BedrockConverseStream => "bedrock-converse-stream",
            Self::GoogleGenerativeAi => "google-generative-ai",
            Self::GoogleVertex => "google-vertex",
            Self::OllamaChat => "ollama-chat",
            Self::AzureOpenAiResponses => "azure-openai-responses",
            Self::OpenAiCodexResponses => "openai-codex-responses",
            Self::GrokCliResponses => "grok-cli-responses",
            Self::AntigravityAcp => "antigravity-acp",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "anthropic-messages" => Self::AnthropicMessages,
            "openai-completions" => Self::OpenAiCompletions,
            "openai-responses" => Self::OpenAiResponses,
            "bedrock-converse-stream" => Self::BedrockConverseStream,
            "google-generative-ai" => Self::GoogleGenerativeAi,
            "google-vertex" => Self::GoogleVertex,
            "ollama-chat" => Self::OllamaChat,
            "azure-openai-responses" => Self::AzureOpenAiResponses,
            "openai-codex-responses" => Self::OpenAiCodexResponses,
            "grok-cli-responses" => Self::GrokCliResponses,
            "antigravity-acp" => Self::AntigravityAcp,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::Xhigh,
            "max" => Self::Max,
            _ => return None,
        })
    }
}

/// $/1M 토큰.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

/// 원본 `CacheRetention`(`"none" | "short" | "long"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    None,
    Short,
    Long,
}

impl CacheRetention {
    pub fn parse(s: &str) -> Option<CacheRetention> {
        match s {
            "none" => Some(CacheRetention::None),
            "short" => Some(CacheRetention::Short),
            "long" => Some(CacheRetention::Long),
            _ => None,
        }
    }
}

/// 원본 `ModelRequestTransform`(`types.ts:1434`): openai-completions·openai-responses 요청의 헤더·본문 조정.
/// 필드가 `None`이면 원본의 `undefined`(키 없음)다. 레코드는 원본 객체처럼 키 차례를 지킨다.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RequestTransform {
    /// `"openai-proxy"`: OpenAI SDK 원격 측정 헤더를 빼고 일반 `Gajae-Code` User-Agent를 쓴다.
    pub profile: Option<String>,
    /// 최종 요청에서 뺄 헤더 이름(대소문자 무시).
    pub strip_headers: Option<Vec<String>>,
    /// 뺀 뒤 넣을 헤더(`None` 값은 그 헤더를 지운다).
    pub set_headers: Option<Vec<(String, Option<String>)>>,
    /// 공급자 기본값 뒤에 합칠 본문 필드(보호 키와 이미 있는 키는 무시).
    pub extra_body: Option<Map<String, Value>>,
}

impl RequestTransform {
    /// 스키마 검사를 마친 JSON 객체에서 읽는다(모양이 맞지 않는 필드는 건너뛴다).
    pub fn from_json(v: &Value) -> Option<RequestTransform> {
        let o = v.as_object()?;
        Some(RequestTransform {
            profile: o.get("profile").and_then(Value::as_str).map(str::to_string),
            strip_headers: o
                .get("stripHeaders")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()),
            set_headers: o.get("setHeaders").and_then(Value::as_object).map(|m| {
                m.iter()
                    .filter(|(_, v)| v.is_null() || v.is_string())
                    .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string)))
                    .collect()
            }),
            extra_body: o.get("extraBody").and_then(Value::as_object).cloned(),
        })
    }

    /// JSON 표현(모델 목록 JSON 경로가 다시 읽는다).
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        if let Some(p) = &self.profile {
            o.insert("profile".into(), Value::from(p.as_str()));
        }
        if let Some(s) = &self.strip_headers {
            o.insert("stripHeaders".into(), Value::from(s.clone()));
        }
        if let Some(s) = &self.set_headers {
            let m: Map<String, Value> = s.iter().map(|(k, v)| (k.clone(), v.as_deref().map_or(Value::Null, Value::from))).collect();
            o.insert("setHeaders".into(), Value::Object(m));
        }
        if let Some(e) = &self.extra_body {
            o.insert("extraBody".into(), Value::Object(e.clone()));
        }
        Value::Object(o)
    }

    /// 원본 `mergeRequestTransform`(`model-registry.ts:1605`): 뒤가 이기되 `setHeaders`·`extraBody`는 키별로 합친다.
    pub fn merge(base: Option<&RequestTransform>, over: Option<&RequestTransform>) -> Option<RequestTransform> {
        let (base, over) = match (base, over) {
            (None, o) => return o.cloned(),
            (b, None) => return b.cloned(),
            (Some(b), Some(o)) => (b, o),
        };
        let set_headers = match &over.set_headers {
            Some(o) => {
                let mut out = base.set_headers.clone().unwrap_or_default();
                for (k, v) in o {
                    match out.iter_mut().find(|(ek, _)| ek == k) {
                        Some(e) => e.1 = v.clone(),
                        None => out.push((k.clone(), v.clone())),
                    }
                }
                Some(out)
            }
            None => base.set_headers.clone(),
        };
        let extra_body = if base.extra_body.is_some() || over.extra_body.is_some() {
            let mut out = base.extra_body.clone().unwrap_or_default();
            for (k, v) in over.extra_body.iter().flatten() {
                out.insert(k.clone(), v.clone());
            }
            Some(out)
        } else {
            None
        };
        Some(RequestTransform {
            profile: over.profile.clone().or_else(|| base.profile.clone()),
            strip_headers: over.strip_headers.clone().or_else(|| base.strip_headers.clone()),
            set_headers,
            extra_body,
        })
    }
}

/// 원본 `LongContextPricing`: 입력(입력+캐시 읽기+캐시 쓰기)이 `threshold`를 넘으면 `cost`로 셈한다.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LongContextPricing {
    pub threshold: f64,
    pub cost: ModelCost,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingConfig {
    /// "effort" | "budget" | "anthropic-adaptive" | ...
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub levels: Vec<String>,
    #[serde(default)]
    pub default_level: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub provider: String,
    pub base_url: String,
    pub reasoning: bool,
    /// "text", "image"
    pub input: Vec<String>,
    pub cost: ModelCost,
    pub context_window: u64,
    pub max_tokens: u64,
    /// 원본 `maxTokensSource === "configured"`: models.yml이 `maxTokens`를 직접 적은 모델. 요청 출력 한도를 생략하면 이 값을 그대로 보낸다
    /// (아니면 `min(maxTokens, 32000)`, `stream.ts` `resolveDefaultRequestMaxTokens`).
    pub max_tokens_configured: bool,
    pub headers: BTreeMap<String, String>,
    /// models.yml의 `compat` 원본 객체(없으면 Null).
    pub compat: Value,
    pub thinking: Option<ThinkingConfig>,
    /// 전송 시 쓸 모델 id(없으면 `id`).
    pub wire_model_id: Option<String>,
    /// 원본 `Model.applyPatchToolType`(`"freeform"`): OpenAI Responses·Codex가 `apply_patch`를 자유 형식(custom) 도구로 선언해도 되는 모델.
    pub apply_patch_tool_type: Option<String>,
    /// 원본 `Model.isOAuth`(`types.ts:1546`): 키가 OAuth 토큰 꼴(`sk-ant-oat`)이 아니어도 OAuth 요청 형태로 보내는 모델.
    /// 정적 `anthropic-messages` 공급자가 `auth`를 안 적으면 참이다(`resolveCustomModelIsOAuth`).
    pub is_oauth: bool,
    /// 원본 `Model.longContextPricing`. 비용 계산은 OpenRouter 발견 모델에서만 이것을 쓴다(`getDiscoveredLongContextCost`).
    pub long_context_pricing: Option<LongContextPricing>,
    /// 원본 `Model.cacheRetention`: 요청이 정하지 않았을 때 쓰는 프롬프트 캐시 보존 기본값(models.yml 모델 값 ?? 공급자 값).
    pub cache_retention: Option<CacheRetention>,
    /// 원본 `Model.streamIdleTimeoutMs`: 이벤트 사이 유휴 감시 시간(ms, 0은 내장 기본값을 끔).
    /// models.yml은 openai-completions·openai-responses 모델에만 싣는다(`isRequestTransformApi`).
    pub stream_idle_timeout_ms: Option<u64>,
    /// 원본 `Model.requestTransform`: openai-completions·openai-responses 요청의 헤더·본문 조정(models.yml).
    pub request_transform: Option<RequestTransform>,
    /// 원본 `Model.contextPromotionTarget`: 맥락이 넘칠 때 옮겨 탈 더 큰 창의 모델(`provider/id`, 아니면 같은 공급자의 id).
    /// `contextPromotion.enabled`일 때만 쓴다.
    pub context_promotion_target: Option<String>,
}

impl Model {
    pub fn wire_id(&self) -> &str {
        self.wire_model_id.as_deref().unwrap_or(&self.id)
    }
    /// 원본 `modelSupportsServiceTier`: `compat.supportsServiceTier === true`인 모델만 OpenAI 호환 `service_tier`를 받는다.
    pub fn supports_service_tier(&self) -> bool {
        self.compat.get("supportsServiceTier") == Some(&Value::Bool(true))
    }
    /// 원본 `modelSupportsUltrafastTier`.
    pub fn supports_ultrafast_tier(&self) -> bool {
        self.compat.get("supportsUltrafastTier") == Some(&Value::Bool(true))
    }
    pub fn supports_images(&self) -> bool {
        self.input.iter().any(|x| x == "image")
    }
}

/// 모델에 노출하는 도구 정의.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema 객체.
    pub parameters: Value,
    /// 원본 `AgentTool.customWireName`: 모델에 보이는 이름(내부 이름과 다를 때만). 호출은 이 이름으로 돌아온다.
    pub custom_wire_name: Option<String>,
    /// 원본 `AgentTool.customFormat`(`{syntax, definition}`): 있으면 OpenAI Responses가 자유 형식(custom) 도구로 선언한다.
    pub custom_format: Option<Value>,
}

impl ToolSpec {
    /// 도구에서 모델용 정의를 만든다. 설명·스키마·와이어 이름은 호출 시점 값이라 모델 변경 뒤에도 맞는다.
    pub fn from_tool(tool: &dyn crate::tool::AgentTool) -> Self {
        Self {
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            parameters: tool.parameters(),
            custom_wire_name: tool.custom_wire_name().map(str::to_string),
            custom_format: tool.custom_format(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Context {
    /// 원본과 같이 문자열 배열.
    pub system_prompt: Vec<String>,
    pub messages: Vec<Message>,
    /// 원본 `context.tools`. `None`(도구를 정하지 않음)과 `Some(vec![])`(이번 턴은 도구 없음)은 판이 다르다:
    /// Anthropic·Responses는 빈 배열도 `tools: []`로 보내고, Completions는 정하지 않았을 때만 도구 이력이 있으면
    /// 빈 `tools`를 넣는다(LiteLLM 경유 Anthropic의 요구).
    pub tools: Option<Vec<ToolSpec>>,
}

impl Context {
    /// 정한 도구 목록(없으면 빈 조각).
    pub fn tool_list(&self) -> &[ToolSpec] {
        self.tools.as_deref().unwrap_or_default()
    }
}

/// 세션이 프로바이더별로 들고 다니는 상태(원본 `providerSessionState`, `agent-session.ts:4848`).
/// 지금은 "이 프로세스에서 이 프로바이더의 응답을 한 번 끝까지 받았다"는 표시만 둔다. OpenAI Responses는 그 뒤부터
/// 저장해 둔 출력 항목을 그대로 되돌려 보낸다(`openai-responses.ts:268-272`, `:483`).
/// 복제본은 같은 상태를 가리킨다.
#[derive(Debug, Clone, Default)]
pub struct ProviderSessionState(std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>);

impl ProviderSessionState {
    pub fn new() -> Self {
        Self::default()
    }

    fn keys(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<String>> {
        // 잠근 채 패닉할 코드가 없다. 그래도 독이 들었으면 안의 값을 그대로 쓴다.
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `key`의 프로바이더가 이 세션에서 응답을 끝까지 낸 적이 있는가.
    pub fn is_warmed(&self, key: &str) -> bool {
        self.keys().contains(key)
    }

    pub fn warm(&self, key: &str) {
        self.keys().insert(key.to_string());
    }

    /// 모델을 바꾸거나 세션을 갈아 끼울 때 비운다(원본 `#closeProviderSessionMap`).
    pub fn clear(&self) {
        self.keys().clear();
    }

    /// 원본 Anthropic 상태의 `fastModeDisabled`: 서버가 fast 모드를 거절해 이 세션에서는 `speed`를 빼고 보낸다.
    pub fn disable_fast_mode(&self, provider: &str) {
        self.keys().insert(format!("fast-mode-disabled\0{provider}"));
    }
    pub fn fast_mode_disabled(&self, provider: &str) -> bool {
        self.keys().contains(&format!("fast-mode-disabled\0{provider}"))
    }
    /// 원본 openai-completions 상태의 `strictToolsDisabled`(키는 공급자·주소·모델): 이 세션에서는 도구 strict를 싣지 않는다.
    pub fn disable_strict_tools(&self, key: &str) {
        self.keys().insert(format!("strict-tools-disabled\0{key}"));
    }
    pub fn strict_tools_disabled(&self, key: &str) -> bool {
        self.keys().contains(&format!("strict-tools-disabled\0{key}"))
    }
    /// 이름 붙은 값(`name\0value`) 중 첫 것. 여러 값을 두는 이름은 [`Self::values`]로 읽는다.
    pub fn value(&self, name: &str) -> Option<String> {
        self.values(name).into_iter().next()
    }
    /// 이름 붙은 값을 모두 읽는다(사전순).
    pub fn values(&self, name: &str) -> Vec<String> {
        let prefix = format!("{name}\0");
        self.keys().range(prefix.clone()..).take_while(|k| k.starts_with(&prefix)).map(|k| k[prefix.len()..].to_string()).collect()
    }
    /// 이름의 값을 하나로 바꾼다(`None`이면 지운다).
    pub fn set_value(&self, name: &str, value: Option<&str>) {
        let prefix = format!("{name}\0");
        let mut keys = self.keys();
        keys.retain(|k| !k.starts_with(&prefix));
        if let Some(v) = value {
            keys.insert(format!("{prefix}{v}"));
        }
    }
    /// 여러 값을 두는 이름에 값을 하나 더한다.
    pub fn add_value(&self, name: &str, value: &str) {
        self.keys().insert(format!("{name}\0{value}"));
    }
    /// 원본 `clearAnthropicFastModeFallback`(`/fast on`으로 다시 켤 때).
    pub fn clear_fast_mode(&self, provider: &str) {
        self.keys().remove(&format!("fast-mode-disabled\0{provider}"));
    }
}

/// 원본 `resolveServiceTier`: 범위 붙은 값(`openai-only`·`claude-only`)은 그 계열에서만 `priority`가 되고, 나머지는 그대로다.
pub fn resolve_service_tier<'a>(tier: Option<&'a str>, provider: &str) -> Option<&'a str> {
    match tier? {
        "" => None,
        "openai-only" => matches!(provider, "openai" | "openai-codex").then_some("priority"),
        "claude-only" => (provider == "anthropic").then_some("priority"),
        t => Some(t),
    }
}

/// 원본 `shouldSendServiceTier`: OpenAI 호환 `service_tier` 필드를 실을지. 모르는 공급자는 명시 지원(`compat`)이 있어야 한다.
pub fn should_send_service_tier(tier: Option<&str>, provider: &str, supports_service_tier: bool, supports_ultrafast: bool) -> bool {
    let resolved = resolve_service_tier(tier, provider);
    if provider == "deepinfra" {
        return resolved == Some("priority");
    }
    if resolved == Some("ultrafast") {
        return matches!(provider, "openai" | "openai-codex") || supports_ultrafast;
    }
    if !matches!(provider, "openai" | "openai-codex") && !supports_service_tier {
        return false;
    }
    matches!(resolved, Some("flex" | "scale" | "priority"))
}

/// 원본 `isFastModeEffectiveForProvider`: `priority`가 그 공급자에서 fast 요청이 되는가.
pub fn is_fast_mode_effective_for_provider(tier: Option<&str>, provider: &str, supports_service_tier: bool) -> bool {
    resolve_service_tier(tier, provider) == Some("priority")
        && (matches!(provider, "openai" | "openai-codex" | "anthropic" | "deepinfra") || supports_service_tier)
}

/// 원본 `parseResolvedServiceTier`: 공급자가 알려 준 등급 중 아는 값만.
pub fn parse_resolved_service_tier(v: Option<&str>) -> Option<&str> {
    v.filter(|t| matches!(*t, "auto" | "default" | "flex" | "scale" | "priority" | "ultrafast"))
}

/// 모델에게 도구를 부르게 하는 정도(원본 `ToolChoice`: `"auto"`·`"none"`·`"required"`·`{type:"tool", name}`).
/// `Named`는 한 도구를 이름으로 강제한다(세션 제목 생성의 `set_title`). 이름은 고정 도구 이름이라 `'static`이다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(&'static str),
}

impl ToolChoice {
    /// 원본 `mapToOpenAICompletionsToolChoice`: 문자열 꼴 또는 `{type:"function", function:{name}}`.
    pub fn completions_value(self) -> Value {
        match self {
            Self::Auto => Value::from("auto"),
            Self::None => Value::from("none"),
            Self::Required => Value::from("required"),
            Self::Named(name) => serde_json::json!({"type": "function", "function": {"name": name}}),
        }
    }

    /// 원본 `mapToOpenAIResponsesToolChoice`: 문자열 꼴 또는 납작한 `{type:"function", name}`.
    pub fn responses_value(self) -> Value {
        match self {
            Self::Named(name) => serde_json::json!({"type": "function", "name": name}),
            other => other.completions_value(),
        }
    }
}

/// Antigravity ACP 실행 모드(원본 `AntigravityAcpMode`: `"bridge"` 기본, `"agent"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AntigravityAcpMode {
    #[default]
    Bridge,
    Agent,
}

/// Antigravity ACP 권한 응답 정책(원본 `AntigravityAcpPermissionMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AntigravityAcpPermissionMode {
    #[default]
    Allow,
    Deny,
}

/// Antigravity CLI ACP 공급자 설정(원본 `AntigravityAcpConfig`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityAcpConfig {
    pub cli_path: Option<String>,
    #[serde(default)]
    pub cli_args: Vec<String>,
    pub cwd: Option<String>,
    pub mode: Option<AntigravityAcpMode>,
    pub permission_mode: Option<AntigravityAcpPermissionMode>,
    pub tool_coalesce_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct StreamOptions {
    pub api_key: Option<String>,
    /// 이 요청의 `api_key`를 공급한 저장 자격증명 행 ID(원본 `StreamOptions.credentialId`, #8100).
    /// 외부·환경변수 키일 때는 `None`.
    pub credential_id: Option<i64>,
    /// 참이면 세션의 `stream_fn`이 요청마다 키를 다시 풀지 않고 `api_key`를 그대로 보낸다
    /// (원본 `#resolveCompactionCandidate`가 정해 넘기는 압축 후보 키, 사용 한도 회전 뒤의 키 포함).
    pub api_key_pinned: bool,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub reasoning: Option<Effort>,
    pub session_id: Option<String>,
    /// 공급자 세션 친화도 ID(원본 `providerSessionId`). 없으면 `session_id`를 쓴다.
    pub provider_session_id: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// 요청 재시도 최대 횟수(None이면 프로바이더 기본값).
    pub request_max_retries: Option<u32>,
    /// 스트림 중간 끊김의 재생 재시도 최대 횟수(`retry.streamMaxRetries`; None이면 프로바이더 기본값).
    pub stream_max_retries: Option<u32>,
    /// 첫 이벤트 감시 시간(`retry.streamFirstEventTimeoutMs`; 0은 감시 끔). env `PI_STREAM_FIRST_EVENT_TIMEOUT_MS`보다 앞선다.
    pub stream_first_event_timeout_ms: Option<u64>,
    /// 세션 재시도의 최대 지연(`retry.maxDelayMs`). 429 경계 재시도 판정의 상한으로 쓴다.
    pub max_retry_delay_ms: Option<u64>,
    pub stream_idle_timeout_ms: Option<u64>,
    /// 세션의 프로바이더별 상태. 없으면 상태를 따지지 않는다(원본에서 `providerSessionState`를 넘기지 않은 호출과 같다).
    pub provider_state: Option<ProviderSessionState>,
    /// 도구 호출을 강제하는지 지시한다. 없으면 요청에 싣지 않는다(프로바이더 기본). 계획 모드 빈 실행이 `Required`를 건다.
    pub tool_choice: Option<ToolChoice>,
    /// 원본 `serviceTier`(`none`이면 None). 범위 붙은 값은 공급자마다 `resolve_service_tier`로 푼다.
    pub service_tier: Option<String>,
    /// HTTP 400으로 실패한 요청을 적어 둘 폴더(원본 `<로그 폴더>/http-400-requests`). 없으면 적지 않는다.
    pub http_400_dump_dir: Option<std::path::PathBuf>,
    /// 원본 `hideThinkingSummary`(설정 `hideThinkingBlock`): Anthropic·Bedrock 사고 `display`를 `omitted`로, Responses·Azure는 추론 요약을 빼고 보낸다.
    pub hide_thinking_summary: bool,
    /// 원본 `fallbackManaged`: 관리형 폴백 사슬(항목 둘 이상)이 재시도를 맡는다. 요청·스트림 재시도 예산을 0으로 두고,
    /// 거절 뒤 요청을 고쳐 다시 보내는 공급자 재시도도 하지 않는다(`stream.ts` 742·1132).
    pub fallback_managed: bool,
    /// 원본 `maintenanceCall`: 압축·핸드오프·제목 생성 등 유지보수 호출 표시.
    pub maintenance_call: bool,
    /// 원본 `initiatorOverride`(예: `"agent"`).
    pub initiator_override: Option<String>,
    /// 원본 `disableReasoning`: 추론 옵션을 명시적으로 비활성화한다(`antigravity-acp`).
    pub disable_reasoning: bool,
    /// Antigravity CLI ACP 공급자 설정(`antigravity-acp` 전용).
    pub antigravity_acp: Option<AntigravityAcpConfig>,
}

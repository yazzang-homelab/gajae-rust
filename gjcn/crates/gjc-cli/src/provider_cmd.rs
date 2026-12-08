//! `/provider` 슬래시 명령의 순수 로직(원본 `slash-commands/builtin-registry.ts`의 `provider` 항목과
//! `setup/provider-onboarding.ts`·`helpers/provider-auth-status.ts` 이식). TUI 배선은
//! `interactive/commands.rs`가 한다 — 이 모듈은 화면이 아니라 문자열·`models.yml`·탐침 결과만 다룬다.
//!
//! 원본 기준 대응:
//! - 인자 파서: `parseProviderSetupSlashArgs`(`builtin-registry.ts` 227~295).
//! - 쓰임새: `providerSetupUsage`(297~308) + `model-onboarding-guidance.ts`의 명령 상수와
//!   `selector-controller.ts`의 `formatProviderOnboardingCommandGuide`.
//! - 프리셋: `provider-presets.json`을 `data/`에 그대로 싣고 `formatProviderPresetList`의 순서
//!   (`provider-ranking.ts`의 `compareRankedProviders`+`providerPresetRankingId`)를 재현한다.
//! - 추가: `addApiCompatibleProvider`(검증·중복 검사·`--discover` 사전 탐침·파일 잠금 뒤 원자 기록)와
//!   `formatProviderSetupResult`, `probeOpenAIModelsList`, `isLocalHttpHost`, `redactProbeUrl`.
//! - 상태: `buildProviderAuthStatusText`(활성 자격 출처·가려진 출처 나열).
//!
//! 원본과 다른 점(근거):
//! - zod는 모델·공급자·compat 키를 스키마 선언 순서로 다시 쓴다(실측: `apiKeyEnv`가 `api` 앞에 온다).
//!   여기서도 같은 키 순서로 정규화하고, Bun `YAML.stringify`의 모양(`key: ` 뒤 개행·배열 `- `·끝 개행 없음)을
//!   흉내 내는 직렬화기를 쓴다. 스칼라 따옴표 규칙은 YAML plain 세트의 보수적 근사다.
//! - 원본의 스키마 오류 문구(zod 이슈)와는 형태가 다르다: 여기서는 `parse_models_yml`가 쓰는 같은 단어로
//!   `Existing models config is invalid at <경로>: <메시지>`를 만든다. 의미 검증(예: 모델에 api 없음)은
//!   원본 스키마도 잡지 않으므로 쓰기 전 검사로는 보지 않는다.
// - `!명령` 저장 키의 usability는 해석해 본 적이 있어야 알 수 있는 런타임 캐시다. 이 구현은 상태 표시에서
//   명령을 실행하지 않고 모두 "알 수 없음"으로 둔다(한 번도 해석 안 한 세션의 원본과 같다).
// - AWS 인스턴스 프로파일·Vertex 메타데이터 서버·Vertex 토큰 캐시는 네트워크 탐침이 필요해 보지 않는다
//   (상태 문구가 그 출처를 빠뜨릴 수 있다). 세션 자격 불가 표시(`hasSessionCredentialUnavailable`)와
//   확장 등록 런타임 공급자 키(`hasRuntimeProviderApiKey`)는 이 재구현에 해당 상태가 없어 항상 거짓이다.
// - ANTHROPIC_FOUNDRY_* 환경 변수와 `--api-key`의 프로바이더 별칭 정규화는 아직 없다.

use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gjc_session::auth_store;
use gjc_session::catalog;
use gjc_session::model_manager::{Http, ReqwestHttp};
use gjc_session::models::{self, CredentialEnv, ModelRegistry, resolve_config_value};
use gjc_session::{Paths, locale_compare};

// ─────────────────────────────────────────────────────────────────────────────
// 상수·프리셋
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `MODEL_ONBOARDING_API_PROVIDER_COMMAND`.
const API_PROVIDER_COMMAND: &str = "/provider add --compat <openai|anthropic> --provider <id> --base-url <url> --api-key-env <ENV> (--model <model> | --discover)";
/// 원본 `MODEL_ONBOARDING_PROVIDER_PRESET_COMMAND`.
const PROVIDER_PRESET_COMMAND: &str = "/provider add --preset <id>";
/// 원본 `MODEL_ONBOARDING_SETUP_COMMAND`.
const SETUP_COMMAND: &str = "gjc setup provider";

/// 원본 `provider-presets.json`(`setup/`에 있던 것을 `data/`에 복사해 싣는다).
const PRESETS_JSON: &str = include_str!("../data/provider-presets.json");

/// 원본 `FAMOUS_PROVIDER_ORDER`(`config/provider-ranking.ts`).
const FAMOUS_PROVIDER_ORDER: [&str; 25] = [
    "openai-codex",
    "openai-codex-device",
    "anthropic",
    "xai",
    "opencode-go",
    "zai",
    "glm-zcode",
    "cline-pass",
    "commandcode-goat",
    "alibaba-token-plan",
    "qwen-portal",
    "kimi-code",
    "moonshot",
    "minimax-code",
    "minimax-code-cn",
    "xiaomi",
    "xiaomi-token-plan-sgp",
    "xiaomi-token-plan-ams",
    "xiaomi-token-plan-cn",
    "opengateway",
    "bizrouter",
    "mara",
    "github-copilot",
    "jetbrains-junie",
    "cursor",
];

/// 원본 `serviceProviderMap`의 키 목록(`listProvidersWithEnvKey`, `ai/src/stream.ts` 130~230).
const SERVICE_PROVIDER_IDS: [&str; 66] = [
    "alibaba-token-plan",
    "openai",
    "google",
    "groq",
    "cerebras",
    "xai",
    "fireworks",
    "firepass",
    "fugu",
    "openrouter",
    "kilo",
    "vercel-ai-gateway",
    "zai",
    "glm-zcode",
    "jetbrains-junie",
    "mistral",
    "minimax",
    "minimax-code",
    "commandcode-goat",
    "minimax-code-cn",
    "opencode-go",
    "opencode-zen",
    "cursor",
    "deepseek",
    "deepinfra",
    "openai-codex",
    "azure-openai",
    "azure-openai-responses",
    "exa",
    "jina",
    "brave",
    "perplexity",
    "tavily",
    "parallel",
    "kagi",
    "keenable",
    "kiro",
    "github-copilot",
    "anthropic",
    "gitlab-duo",
    "google-vertex",
    "amazon-bedrock",
    "synthetic",
    "cloudflare-ai-gateway",
    "huggingface",
    "litellm",
    "moonshot",
    "nvidia",
    "nanogpt",
    "lm-studio",
    "omlx",
    "rapid-mlx",
    "ollama",
    "ollama-cloud",
    "llama.cpp",
    "qianfan",
    "qwen-portal",
    "together",
    "zenmux",
    "opengateway",
    "bizrouter",
    "mara",
    "venice",
    "vllm",
    "sglang",
    "xiaomi",
];

/// 원본 `ProviderPreset`.
#[derive(Debug, Clone)]
pub struct ProviderPreset {
    pub id: String,
    pub aliases: Vec<String>,
    pub name: String,
    pub description: String,
    pub compatibility: &'static str,
    pub api: &'static str,
    pub provider_id: String,
    pub base_url: Option<String>,
    pub api_key_env: String,
    pub models: Vec<String>,
    pub model_api: Vec<(String, String)>,
    /// `compat` 원본(쓸 때 `MODEL_COMPAT_KEY_ORDER`로 정규화).
    pub compat: Option<Map<String, Value>>,
    /// `discovery` 원본(쓸 때 `DISCOVERY_KEY_ORDER`로 정규화).
    pub discovery: Option<Map<String, Value>>,
    pub parameterized: bool,
}

/// 내장 프리셋을 한 번 파싱해 돌려준다.
pub fn presets() -> &'static [ProviderPreset] {
    static PRESETS: std::sync::OnceLock<Vec<ProviderPreset>> = std::sync::OnceLock::new();
    PRESETS.get_or_init(|| {
        let parsed: Vec<Value> = serde_json::from_str(PRESETS_JSON).expect("provider-presets.json");
        parsed
            .into_iter()
            .map(|v| {
                let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
                let list = |k: &str| {
                    v.get(k).and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                };
                let model_api = v
                    .get("modelApi")
                    .and_then(Value::as_object)
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, x)| x.as_str().map(|x| (k.clone(), x.to_string())))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                ProviderPreset {
                    id: s("id").unwrap_or_default(),
                    aliases: list("aliases").unwrap_or_default(),
                    name: s("name").unwrap_or_default(),
                    description: s("description").unwrap_or_default(),
                    compatibility: if s("compatibility").as_deref() == Some("anthropic") {
                        "anthropic"
                    } else {
                        "openai"
                    },
                    api: match s("api").as_deref() {
                        Some("openai-completions") => "openai-completions",
                        Some("anthropic-messages") => "anthropic-messages",
                        _ => "openai-responses",
                    },
                    provider_id: s("providerId").unwrap_or_default(),
                    base_url: s("baseUrl"),
                    api_key_env: s("apiKeyEnv").unwrap_or_default(),
                    models: list("models").unwrap_or_default(),
                    model_api,
                    compat: v.get("compat").and_then(Value::as_object).cloned(),
                    discovery: v.get("discovery").and_then(Value::as_object).cloned(),
                    parameterized: v
                        .get("parameterized")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }
            })
            .collect()
    })
}

/// 원본 `famousProviderIndex`.
fn famous_index(id: &str) -> Option<usize> {
    FAMOUS_PROVIDER_ORDER.iter().position(|f| *f == id)
}

/// 원본 `findProviderPreset`: id 또는 별칭(소문자 정규화).
fn find_preset(value: &str) -> Option<&'static ProviderPreset> {
    let normalized = value.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    presets()
        .iter()
        .find(|p| p.id == normalized || p.aliases.contains(&normalized))
}

/// 원본 `providerPresetRankingId`: [providerId, id, ...aliases] 중 첫 famous, 없으면 id.
fn preset_ranking_id(preset: &ProviderPreset) -> &str {
    std::iter::once(preset.provider_id.as_str())
        .chain(std::iter::once(preset.id.as_str()))
        .chain(preset.aliases.iter().map(String::as_str))
        .find(|id| famous_index(id).is_some())
        .unwrap_or(&preset.id)
}

/// 원본 `formatProviderPresetList`: famous 등급 → 등급 내 색인 → 라벨 → id 순.
pub fn format_provider_preset_list() -> String {
    let mut ranked: Vec<(&'static ProviderPreset, usize, usize)> = presets()
        .iter()
        .map(|p| {
            let rank_id = preset_ranking_id(p);
            // authState "none"으로 정렬하므로 famous면 tier 2, 아니면 tier 3(다른 등급은 없다).
            let famous = famous_index(rank_id);
            (
                p,
                if famous.is_some() { 2 } else { 3 },
                famous.unwrap_or(usize::MAX),
            )
        })
        .collect();
    ranked.sort_by(|(a, at, ar), (b, bt, br)| {
        at.cmp(bt)
            .then(ar.cmp(br))
            .then_with(|| locale_compare(&a.name, &b.name))
            .then_with(|| locale_compare(&a.id, &b.id))
    });
    ranked
        .iter()
        .map(|(p, _, _)| {
            let aliases = if p.aliases.is_empty() {
                String::new()
            } else {
                format!(" (aliases: {})", p.aliases.join(", "))
            };
            format!("{}{}: {}", p.id, aliases, p.description)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 원본 `providerSetupUsage`.
pub fn provider_setup_usage() -> String {
    [
        "Provider onboarding".to_string(),
        "Presets: /provider add --preset <id> [--force]".to_string(),
        "Aliases include minimax, zai, alibaba, cline, command-code, goat, ionet, runcrate, cheaper-inference, standardcompute, uberllm, requesty, llmtr, worldrouter, and teamorouter.".to_string(),
        format!("API providers: {API_PROVIDER_COMMAND} [--force]"),
        format!("Available presets:\n{}", format_provider_preset_list()),
        "Credential status: /provider status".to_string(),
        "OAuth/subscription providers: /provider login [provider-id] or /login [provider-id]".to_string(),
        "Headless OAuth callbacks can be pasted with /login <redirect URL or code>.".to_string(),
    ]
    .join("\n")
}

/// 원본 `formatProviderOnboardingCommandGuide`(`selector-controller.ts` 244).
pub fn onboarding_guide() -> String {
    [
        "Provider preset setup:",
        PROVIDER_PRESET_COMMAND,
        "Custom API-compatible provider setup:",
        API_PROVIDER_COMMAND,
        SETUP_COMMAND,
    ]
    .join("\n")
}

// ─────────────────────────────────────────────────────────────────────────────
// `/provider add` 인자 파서(원본 `parseProviderSetupSlashArgs`)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct SetupArgs {
    pub preset: Option<String>,
    pub compat: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub rejected_raw_api_key: bool,
    pub force: bool,
    pub discover: bool,
    pub models: Vec<String>,
}

/// 원본과 같은 규칙: `--force`/`-f`·`--discover`는 플래그, 알 수 없는 옵션은 값을 소비하지 않고 건너뛰고,
/// 첫 비옵션 토큰은 프리셋이 된다.
pub fn parse_setup_args(args: &str) -> SetupArgs {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let mut out = SetupArgs::default();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if token == "--force" || token == "-f" {
            out.force = true;
            i += 1;
            continue;
        }
        if token == "--discover" {
            out.discover = true;
            i += 1;
            continue;
        }
        if !token.starts_with('-') && out.preset.is_none() {
            out.preset = Some(token.to_string());
            i += 1;
            continue;
        }
        let Some(value) = tokens.get(i + 1).copied() else {
            i += 1;
            continue;
        };
        match token {
            "--preset" => out.preset = Some(value.to_string()),
            "--compat" => out.compat = Some(value.to_string()),
            "--provider" => out.provider = Some(value.to_string()),
            "--base-url" => out.base_url = Some(value.to_string()),
            "--api-key" => out.rejected_raw_api_key = true,
            "--api-key-env" => out.api_key_env = Some(value.to_string()),
            "--model" | "--models" => out.models.push(value.to_string()),
            _ => {
                // 알 수 없는 옵션: 원본도 값을 소비하지 않고 다음 토큰으로 넘어간다.
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    out
}

/// 원본 `parseProviderCompatibility`.
fn parse_compatibility(value: &str) -> Result<&'static str, String> {
    let normalized = value.trim().to_lowercase();
    if matches!(normalized.as_str(), "openai" | "openai-compatible" | "oai") {
        return Ok("openai");
    }
    if matches!(
        normalized.as_str(),
        "anthropic" | "anthropic-compatible" | "claude"
    ) {
        return Ok("anthropic");
    }
    Err("Provider compatibility must be 'openai' or 'anthropic'.".to_string())
}

/// 원본 `apiForCompatibility`.
fn api_for_compatibility(compatibility: &str) -> &'static str {
    if compatibility == "openai" {
        "openai-responses"
    } else {
        "anthropic-messages"
    }
}

/// 원본 `normalizeProviderId`.
fn normalize_provider_id(id: &str) -> String {
    id.trim().to_lowercase()
}

/// 원본 `parseModelList`: 쉼표 분해·공백 정리·중복 제거(첫 등장 순).
fn parse_model_list(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in values {
        for part in value.split(',') {
            let part = part.trim();
            if !part.is_empty() && seen.insert(part.to_string()) {
                out.push(part.to_string());
            }
        }
    }
    out
}

/// 원본 `isLocalHttpHost`.
fn is_local_http_host(hostname: &str) -> bool {
    let normalized = hostname.to_lowercase();
    let normalized = normalized
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&normalized);
    normalized == "localhost"
        || normalized == "127.0.0.1"
        || normalized == "::1"
        || normalized.ends_with(".localhost")
        || {
            // /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/
            let parts: Vec<&str> = normalized.split('.').collect();
            parts.len() == 4
                && parts[0] == "127"
                && parts[1..]
                    .iter()
                    .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        }
}

// ─────────────────────────────────────────────────────────────────────────────
// `addApiCompatibleProvider`
// ─────────────────────────────────────────────────────────────────────────────

/// 검증 뒤 `add` 입력.
#[derive(Debug, Default)]
pub struct AddInput {
    pub compatibility: Option<String>,
    pub preset: Option<String>,
    pub provider_id: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub models: Vec<String>,
    pub force: bool,
    pub discover: bool,
    /// 원본 `modelsPath`(`gjc setup provider --models-path`). 없으면 기본 `models.yml`.
    pub models_path: Option<PathBuf>,
}

/// 원본 `ProviderSetupResult`의 표시용 부분.
#[derive(Debug, Clone)]
pub struct SetupResult {
    pub provider_id: String,
    pub compatibility: String,
    /// 원본 결과에는 `api`가 있지만 결과 문구에는 안 나간다.
    #[allow(dead_code)]
    pub api: String,
    pub base_url: String,
    pub model_ids: Vec<String>,
    pub models_path: PathBuf,
    pub credential_source: &'static str,
    pub discovery_enabled: bool,
    pub discovery_type: Option<String>,
    pub preset: Option<String>,
    pub preset_name: Option<String>,
}

struct Validated {
    provider_id: String,
    base_url: String,
    /// `credentialSource == "env"`이면 환경 변수 이름.
    api_key: String,
    credential_source: &'static str,
    models: Vec<String>,
    compatibility: String,
    api: &'static str,
    model_api: Vec<(String, String)>,
    compat: Option<Map<String, Value>>,
    discovery: Option<Map<String, Value>>,
    preset: Option<&'static ProviderPreset>,
}

/// 원본 `resolvePresetInput`.
fn resolve_preset_input(input: &AddInput) -> Result<Validated, String> {
    let preset = input.preset.as_deref().and_then(find_preset);
    // 원본은 호출자가 `parseProviderCompatibility`를 인자 조립 단계에서 먼저 돌리므로 잘못된
    // `--compat`은 알 수 없는 프리셋을 포함한 모든 검사보다 먼저 실패한다.
    let parsed_compat: Option<&'static str> = input
        .compatibility
        .as_deref()
        .map(parse_compatibility)
        .transpose()?;
    if input.preset.is_some() && preset.is_none() {
        return Err(format!(
            "Unknown provider preset '{}'. Available presets:\n{}",
            input.preset.as_deref().unwrap_or_default(),
            format_provider_preset_list()
        ));
    }
    if let Some(p) = preset {
        if let Some(compat) = parsed_compat
            && compat != p.compatibility
        {
            return Err(format!(
                "Provider preset '{}' is {}-compatible; omit --compat or use '{}'.",
                p.id, p.compatibility, p.compatibility
            ));
        }
        if input.base_url.is_some() && !p.parameterized {
            return Err(format!(
                "Provider preset '{}' uses a fixed base URL; omit --base-url or use --compat openai for a custom provider.",
                p.id
            ));
        }
        if p.parameterized && input.base_url.is_none() {
            return Err(format!(
                "Provider preset '{}' requires --base-url <url> (your proxy endpoint). Use --compat openai for a fully custom provider instead.",
                p.id
            ));
        }
        if !input.models.is_empty() {
            let catalog_mode = if !p.models.is_empty() {
                "uses fixed model ids"
            } else {
                "discovers models automatically"
            };
            return Err(format!(
                "Provider preset '{}' {}; omit --model or use --compat openai for a custom provider.",
                p.id, catalog_mode
            ));
        }
        if let Some(env_name) = &input.api_key_env
            && !p.parameterized
            && env_name.trim() != p.api_key_env
        {
            return Err(format!(
                "Provider preset '{}' uses {}; omit --api-key-env or use --compat openai for a custom provider.",
                p.id, p.api_key_env
            ));
        }
    }
    let Some(compatibility) = preset
        .map(|p| p.compatibility.to_string())
        .or_else(|| parsed_compat.map(str::to_string))
    else {
        return Err("Provider compatibility is required unless --preset is used.".to_string());
    };
    if input.discover && preset.is_some() {
        return Err(format!(
            "Provider preset '{}' manages its own model catalog; omit --discover or use --compat openai for a custom provider.",
            preset.map(|p| p.id.clone()).unwrap_or_default()
        ));
    }
    if input.discover && compatibility != "openai" {
        return Err("Model discovery (--discover) requires an OpenAI-compatible provider; use --compat openai.".to_string());
    }
    Ok(Validated {
        provider_id: input
            .provider_id
            .clone()
            .or_else(|| preset.map(|p| p.provider_id.clone()))
            .unwrap_or_default(),
        base_url: input
            .base_url
            .clone()
            .or_else(|| preset.and_then(|p| p.base_url.clone()))
            .unwrap_or_default(),
        api_key: input
            .api_key_env
            .clone()
            .or_else(|| preset.map(|p| p.api_key_env.clone()))
            .unwrap_or_default(),
        credential_source: "env",
        models: if !input.models.is_empty() {
            input.models.clone()
        } else {
            preset.map(|p| p.models.clone()).unwrap_or_default()
        },
        compatibility: compatibility.clone(),
        api: preset
            .map(|p| p.api)
            .unwrap_or_else(|| api_for_compatibility(compatibility.as_str())),
        model_api: preset.map(|p| p.model_api.clone()).unwrap_or_default(),
        compat: preset.and_then(|p| p.compat.clone()),
        discovery: preset.and_then(|p| p.discovery.clone()),
        preset,
    })
}

const PROVIDER_ID_PATTERN: fn(&str) -> bool = |id: &str| {
    let mut chars = id.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' || c == '-'
        })
};

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 원본 `validateModelApi`.
fn validate_model_api(
    model_api: &[(String, String)],
    models: &[String],
    preset_id: &str,
) -> Result<(), String> {
    let valid = [
        "openai-responses",
        "openai-completions",
        "anthropic-messages",
    ];
    let model_set: HashSet<&str> = models.iter().map(String::as_str).collect();
    for (key, value) in model_api {
        if !model_set.contains(key.as_str()) {
            return Err(format!(
                "Provider preset '{}' declares modelApi for unknown model '{}'.",
                preset_id, key
            ));
        }
        if !valid.contains(&value.as_str()) {
            return Err(format!(
                "Provider preset '{}' declares invalid modelApi value '{}' for model '{}'.",
                preset_id, value, key
            ));
        }
    }
    Ok(())
}

/// 원본 `validateSetupInput`.
fn validate_setup_input(input: &AddInput) -> Result<Validated, String> {
    let mut resolved = resolve_preset_input(input)?;
    if resolved.provider_id.is_empty() {
        return Err("Provider id is required.".to_string());
    }
    if resolved.base_url.is_empty() {
        return Err("Base URL is required.".to_string());
    }
    resolved.provider_id = normalize_provider_id(&resolved.provider_id);
    if !PROVIDER_ID_PATTERN(&resolved.provider_id) {
        return Err(
            "Provider id must use lowercase letters, numbers, dots, underscores, or hyphens."
                .to_string(),
        );
    }
    let base_url = resolved.base_url.trim().to_string();
    let url = url::Url::parse(&base_url)
        .map_err(|_| "Base URL must be a valid absolute URL.".to_string())?;
    if url.scheme() != "https" && url.scheme() != "http" {
        return Err("Base URL must use http or https.".to_string());
    }
    if url.scheme() == "http" && !is_local_http_host(url.host_str().unwrap_or_default()) {
        return Err(
            "Base URL must use https unless it targets localhost or a loopback address."
                .to_string(),
        );
    }
    resolved.base_url = base_url;

    let api_key_env = resolved.api_key.trim().to_string();
    if !api_key_env.is_empty() && !is_env_name(&api_key_env) {
        return Err(
            "API key environment variable must be a valid environment variable name.".to_string(),
        );
    }
    if api_key_env.is_empty() {
        return Err("API key is required.".to_string());
    }
    resolved.api_key = api_key_env;

    resolved.models = parse_model_list(&resolved.models);
    if resolved.discovery.is_none() && input.discover {
        resolved.discovery = Some(Map::from_iter([(
            "type".to_string(),
            Value::String("openai-models-list".to_string()),
        )]));
    }
    if resolved.models.is_empty() && resolved.discovery.is_none() {
        return Err(
            "At least one model id or model discovery is required. Use --model <id> or --discover."
                .to_string(),
        );
    }
    validate_model_api(
        &resolved.model_api,
        &resolved.models,
        resolved
            .preset
            .map(|p| p.id.as_str())
            .unwrap_or(&resolved.provider_id),
    )?;
    Ok(resolved)
}

// ─────────────────────────────────────────────────────────────────────────────
// models.yml 읽기·검증·쓰기
// ─────────────────────────────────────────────────────────────────────────────

/// 최상위 허용 키(원본 `ModelsConfigSchema`).
const TOP_KEYS: [&str; 4] = ["providers", "modelBindings", "equivalence", "profiles"];
/// 공급자 허용 키(원본 `ProviderConfigSchema` 선언 순서 — zod는 이 순서로 다시 쓴다).
const PROVIDER_KEY_ORDER: [&str; 19] = [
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
/// 모델 항목 허용 키(`ModelDefinitionSchema` 선언 순서).
const MODEL_KEY_ORDER: [&str; 19] = [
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
/// `modelOverrides` 값 키(`ModelOverrideSchema` 선언 순서).
const MODEL_OVERRIDE_KEY_ORDER: [&str; 16] = [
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
/// `ModelCompatSchema` 선언 순서.
const MODEL_COMPAT_KEY_ORDER: [&str; 32] = [
    "supportsStore",
    "supportsDeveloperRole",
    "sendSessionHeaders",
    "supportsResponsesSessionAffinity",
    "supportsServiceTier",
    "supportsUltrafastTier",
    "supportsMultipleSystemMessages",
    "supportsReasoningEffort",
    "reasoningEffortMap",
    "maxTokensField",
    "supportsUsageInStreaming",
    "requiresToolResultName",
    "requiresMistralToolIds",
    "requiresAssistantAfterToolResult",
    "requiresThinkingAsText",
    "reasoningContentField",
    "requiresReasoningContentForToolCalls",
    "allowsSyntheticReasoningContentForToolCalls",
    "requiresAssistantContentForToolCalls",
    "supportsToolChoice",
    "supportsForcedToolChoice",
    "toolChoiceSupport",
    "disableReasoningOnForcedToolChoice",
    "disableReasoningOnToolChoice",
    "thinkingFormat",
    "openRouterRouting",
    "vercelGatewayRouting",
    "extraBody",
    "supportsStrictMode",
    "toolStrictMode",
    "supportsLongCacheRetention",
    "promptCacheMode",
];
/// `ProviderDiscoverySchema` 선언 순서.
const DISCOVERY_KEY_ORDER: [&str; 5] = [
    "type",
    "apiByModelPrefix",
    "modelsDevProvider",
    "outputModalities",
    "inputModalities",
];
/// `ReasoningEffortMapSchema` 선언 순서.
const EFFORT_MAP_KEY_ORDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
/// `ModelThinkingSchema` 선언 순서.
const THINKING_KEY_ORDER: [&str; 5] = ["minLevel", "maxLevel", "mode", "defaultLevel", "levels"];
/// 비용 객체(`cost`) 선언 순서.
const COST_KEY_ORDER: [&str; 4] = ["input", "output", "cacheRead", "cacheWrite"];
/// `openaiCompat`(`LocalOpenAICompatSchema`) 선언 순서.
const OPENAI_COMPAT_KEY_ORDER: [&str; 3] = ["baseUrl", "apiKey", "apiKeyEnv"];
/// `RequestTransformSchema` 선언 순서.
const REQUEST_TRANSFORM_KEY_ORDER: [&str; 3] = ["profile", "stripHeaders", "setHeaders"];
/// `CacheRetentionSchema` 값.
const CACHE_RETENTION_VALUES: [&str; 3] = ["none", "short", "long"];
/// 공급자 `auth` 값.
const PROVIDER_AUTH_VALUES: [&str; 3] = ["apiKey", "none", "oauth"];
/// 공급자·모델 `api` 값(`ProviderConfigSchema`/`ModelDefinitionSchema`의 enum, #8171/#8197).
const PROVIDER_API_VALUES: [&str; 13] = [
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
/// `discovery.type` 값(#7882: `rapid-mlx` 포함).
const DISCOVERY_TYPE_VALUES: [&str; 9] = [
    "ollama",
    "llama.cpp",
    "lm-studio",
    "omlx",
    "rapid-mlx",
    "vllm",
    "sglang",
    "openai-models-list",
    "models-dev",
];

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

fn invalid_at(path: &str, msg: impl AsRef<str>) -> String {
    format!(
        "Existing models config is invalid at {}: {}",
        if path.is_empty() { "root" } else { path },
        msg.as_ref()
    )
}

/// `path` 아래 객체의 알 수 없는 키를 거른다(zod `.strict()`와 같은 오류 모양).
fn check_keys(obj: &Map<String, Value>, allowed: &[&str], path: &str) -> Result<(), String> {
    let unknown: Vec<&String> = obj
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(invalid_at(
        path,
        format!(
            "Unrecognized key(s) in object: {}",
            unknown
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ))
}

fn expect_object<'a>(v: &'a Value, path: &str) -> Result<&'a Map<String, Value>, String> {
    v.as_object().ok_or_else(|| {
        invalid_at(
            path,
            format!("Invalid input: expected object, received {}", type_name(v)),
        )
    })
}

fn check_nonempty_str(v: Option<&Value>, path: &str, required: bool) -> Result<(), String> {
    match v {
        None if required => Err(invalid_at(
            path,
            "Invalid input: expected string, received undefined",
        )),
        None => Ok(()),
        Some(Value::String(s)) if !s.is_empty() => Ok(()),
        Some(Value::String(_)) => Err(invalid_at(path, "Invalid input: expected non-empty string")),
        Some(other) => Err(invalid_at(
            path,
            format!(
                "Invalid input: expected string, received {}",
                type_name(other)
            ),
        )),
    }
}

fn check_enum_str(v: Option<&Value>, path: &str, values: &[&str]) -> Result<(), String> {
    match v {
        None => Ok(()),
        Some(Value::String(s)) if values.contains(&s.as_str()) => Ok(()),
        Some(_) => Err(invalid_at(
            path,
            format!(
                "Invalid option: expected one of {}",
                values
                    .iter()
                    .map(|v| format!("\"{v}\""))
                    .collect::<Vec<_>>()
                    .join("|")
            ),
        )),
    }
}

fn check_bool(v: Option<&Value>, path: &str) -> Result<(), String> {
    match v {
        None | Some(Value::Bool(_)) => Ok(()),
        Some(other) => Err(invalid_at(
            path,
            format!(
                "Invalid input: expected boolean, received {}",
                type_name(other)
            ),
        )),
    }
}

fn check_number(v: Option<&Value>, path: &str) -> Result<(), String> {
    match v {
        None | Some(Value::Number(_)) => Ok(()),
        Some(other) => Err(invalid_at(
            path,
            format!(
                "Invalid input: expected number, received {}",
                type_name(other)
            ),
        )),
    }
}

fn check_string_map(v: Option<&Value>, path: &str) -> Result<(), String> {
    match v {
        None => Ok(()),
        Some(Value::Object(o)) => {
            for (i, (k, x)) in o.iter().enumerate() {
                if !x.is_string() {
                    return Err(invalid_at(
                        &format!("{path}/{k}"),
                        format!(
                            "Invalid input: expected string, received {} (key {i})",
                            type_name(x)
                        ),
                    ));
                }
            }
            Ok(())
        }
        Some(other) => Err(invalid_at(
            path,
            format!(
                "Invalid input: expected object, received {}",
                type_name(other)
            ),
        )),
    }
}

/// `compat` 객체의 형태(키 집합·몇몇 타입)를 검사한다(zod의 `ModelCompatSchema`와 같은 수준만).
fn check_compat(v: &Value, path: &str) -> Result<(), String> {
    let o = expect_object(v, path)?;
    check_keys(o, &MODEL_COMPAT_KEY_ORDER, path)?;
    for key in [
        "supportsStore",
        "supportsDeveloperRole",
        "sendSessionHeaders",
        "supportsResponsesSessionAffinity",
        "supportsServiceTier",
        "supportsUltrafastTier",
        "supportsMultipleSystemMessages",
        "supportsReasoningEffort",
        "supportsUsageInStreaming",
        "requiresToolResultName",
        "requiresMistralToolIds",
        "requiresAssistantAfterToolResult",
        "requiresThinkingAsText",
        "requiresReasoningContentForToolCalls",
        "allowsSyntheticReasoningContentForToolCalls",
        "requiresAssistantContentForToolCalls",
        "supportsToolChoice",
        "supportsForcedToolChoice",
        "disableReasoningOnForcedToolChoice",
        "disableReasoningOnToolChoice",
        "supportsStrictMode",
        "supportsLongCacheRetention",
    ] {
        check_bool(o.get(key), &format!("{path}/{key}"))?;
    }
    check_enum_str(
        o.get("maxTokensField"),
        &format!("{path}/maxTokensField"),
        &["max_completion_tokens", "max_tokens"],
    )?;
    check_enum_str(
        o.get("reasoningContentField"),
        &format!("{path}/reasoningContentField"),
        &["reasoning_content", "reasoning", "reasoning_text"],
    )?;
    check_enum_str(
        o.get("toolChoiceSupport"),
        &format!("{path}/toolChoiceSupport"),
        &["none", "auto", "required", "named"],
    )?;
    check_enum_str(
        o.get("thinkingFormat"),
        &format!("{path}/thinkingFormat"),
        &["openai", "openrouter", "zai", "qwen", "qwen-chat-template"],
    )?;
    check_enum_str(
        o.get("toolStrictMode"),
        &format!("{path}/toolStrictMode"),
        &["all_strict", "none"],
    )?;
    check_enum_str(
        o.get("promptCacheMode"),
        &format!("{path}/promptCacheMode"),
        &["none", "explicit", "automatic"],
    )?;
    if let Some(map) = o.get("reasoningEffortMap") {
        let m = expect_object(map, &format!("{path}/reasoningEffortMap"))?;
        check_keys(
            m,
            &EFFORT_MAP_KEY_ORDER,
            &format!("{path}/reasoningEffortMap"),
        )?;
    }
    if let Some(eb) = o.get("extraBody") {
        expect_object(eb, &format!("{path}/extraBody"))?;
    }
    for routing in ["openRouterRouting", "vercelGatewayRouting"] {
        if let Some(r) = o.get(routing) {
            let m = expect_object(r, &format!("{path}/{routing}"))?;
            check_keys(m, &["only", "order"], &format!("{path}/{routing}"))?;
        }
    }
    Ok(())
}

fn check_thinking(v: &Value, path: &str) -> Result<(), String> {
    let o = expect_object(v, path)?;
    check_keys(o, &THINKING_KEY_ORDER, path)
}

fn check_model_value(
    m: &Value,
    path: &str,
    allowed: &[&str],
    require_id: bool,
) -> Result<(), String> {
    let o = expect_object(m, path)?;
    check_keys(o, allowed, path)?;
    if require_id {
        check_nonempty_str(o.get("id"), &format!("{path}/id"), true)?;
    }
    check_nonempty_str(o.get("name"), &format!("{path}/name"), false)?;
    check_nonempty_str(o.get("baseUrl"), &format!("{path}/baseUrl"), false)?;
    check_enum_str(o.get("api"), &format!("{path}/api"), &PROVIDER_API_VALUES)?;
    check_bool(o.get("reasoning"), &format!("{path}/reasoning"))?;
    for key in ["contextWindow", "maxTokens", "premiumMultiplier"] {
        check_number(o.get(key), &format!("{path}/{key}"))?;
    }
    check_string_map(o.get("headers"), &format!("{path}/headers"))?;
    if let Some(t) = o.get("thinking") {
        check_thinking(t, &format!("{path}/thinking"))?;
    }
    if let Some(c) = o.get("cost") {
        let co = expect_object(c, &format!("{path}/cost"))?;
        check_keys(co, &COST_KEY_ORDER, &format!("{path}/cost"))?;
        for key in COST_KEY_ORDER {
            check_number(co.get(key), &format!("{path}/cost/{key}"))?;
        }
    }
    if let Some(c) = o.get("compat") {
        check_compat(c, &format!("{path}/compat"))?;
    }
    if let Some(rt) = o.get("requestTransform") {
        let r = expect_object(rt, &format!("{path}/requestTransform"))?;
        check_keys(
            r,
            &REQUEST_TRANSFORM_KEY_ORDER,
            &format!("{path}/requestTransform"),
        )?;
    }
    check_enum_str(
        o.get("cacheRetention"),
        &format!("{path}/cacheRetention"),
        &CACHE_RETENTION_VALUES,
    )?;
    Ok(())
}

/// `providers` 한 건의 스키마 수준 검사(원본 `ModelsConfigSchema.safeParse`의 형태 오류만).
fn check_provider_config(name: &str, v: &Value) -> Result<(), String> {
    let path = format!("/providers/{name}");
    let o = expect_object(v, &path)?;
    check_keys(o, &PROVIDER_KEY_ORDER, &path)?;
    for key in ["baseUrl", "apiKey", "apiKeyEnv"] {
        check_nonempty_str(o.get(key), &format!("{path}/{key}"), false)?;
    }
    check_enum_str(o.get("credential"), &format!("{path}/credential"), &["store"])?;
    check_enum_str(o.get("api"), &format!("{path}/api"), &PROVIDER_API_VALUES)?;
    check_string_map(o.get("headers"), &format!("{path}/headers"))?;
    if let Some(c) = o.get("compat") {
        check_compat(c, &format!("{path}/compat"))?;
    }
    check_enum_str(
        o.get("webSearch"),
        &format!("{path}/webSearch"),
        &["on", "off", "auto"],
    )?;
    check_bool(o.get("authHeader"), &format!("{path}/authHeader"))?;
    check_enum_str(
        o.get("auth"),
        &format!("{path}/auth"),
        &PROVIDER_AUTH_VALUES,
    )?;
    if let Some(d) = o.get("discovery") {
        let dp = format!("{path}/discovery");
        let d = expect_object(d, &dp)?;
        check_keys(d, &DISCOVERY_KEY_ORDER, &dp)?;
        check_enum_str(d.get("type"), &format!("{dp}/type"), &DISCOVERY_TYPE_VALUES)?;
        check_nonempty_str(
            d.get("modelsDevProvider"),
            &format!("{dp}/modelsDevProvider"),
            false,
        )?;
        if let Some(map) = d.get("apiByModelPrefix") {
            let m = expect_object(map, &format!("{dp}/apiByModelPrefix"))?;
            for (k, x) in m {
                match x.as_str() {
                    Some("openai-completions") | Some("anthropic-messages") => {}
                    _ => {
                        return Err(invalid_at(
                            &format!("{dp}/apiByModelPrefix/{k}"),
                            "Invalid option: expected one of \"openai-completions\"|\"anthropic-messages\"",
                        ));
                    }
                }
            }
        }
        for key in ["outputModalities", "inputModalities"] {
            if let Some(list) = d.get(key) {
                let Some(items) = list.as_array() else {
                    return Err(invalid_at(
                        &format!("{dp}/{key}"),
                        format!(
                            "Invalid input: expected array, received {}",
                            type_name(list)
                        ),
                    ));
                };
                if items.is_empty() {
                    return Err(invalid_at(
                        &format!("{dp}/{key}"),
                        "Invalid input: expected array to have >0 items",
                    ));
                }
                for (i, x) in items.iter().enumerate() {
                    if !x.is_string() {
                        return Err(invalid_at(
                            &format!("{dp}/{key}/{i}"),
                            format!("Invalid input: expected string, received {}", type_name(x)),
                        ));
                    }
                }
            }
        }
    }
    if let Some(rt) = o.get("requestTransform") {
        let r = expect_object(rt, &format!("{path}/requestTransform"))?;
        check_keys(
            r,
            &REQUEST_TRANSFORM_KEY_ORDER,
            &format!("{path}/requestTransform"),
        )?;
    }
    match o.get("models") {
        None => {}
        Some(Value::Array(items)) => {
            for (i, m) in items.iter().enumerate() {
                check_model_value(m, &format!("{path}/models/{i}"), &MODEL_KEY_ORDER, true)?;
            }
        }
        Some(other) => {
            return Err(invalid_at(
                &format!("{path}/models"),
                format!(
                    "Invalid input: expected array, received {}",
                    type_name(other)
                ),
            ));
        }
    }
    if let Some(mo) = o.get("modelOverrides") {
        let mp = format!("{path}/modelOverrides");
        let mo = expect_object(mo, &mp)?;
        for (k, ov) in mo {
            check_model_value(ov, &format!("{mp}/{k}"), &MODEL_OVERRIDE_KEY_ORDER, false)?;
        }
    }
    check_bool(
        o.get("disableStrictTools"),
        &format!("{path}/disableStrictTools"),
    )?;
    check_enum_str(
        o.get("transport"),
        &format!("{path}/transport"),
        &["pi-native"],
    )?;
    check_enum_str(
        o.get("cacheRetention"),
        &format!("{path}/cacheRetention"),
        &CACHE_RETENTION_VALUES,
    )?;
    check_number(
        o.get("streamIdleTimeoutMs"),
        &format!("{path}/streamIdleTimeoutMs"),
    )?;
    if let Some(oc) = o.get("openaiCompat") {
        let op = format!("{path}/openaiCompat");
        let oc = expect_object(oc, &op)?;
        check_keys(oc, &OPENAI_COMPAT_KEY_ORDER, &op)?;
        check_nonempty_str(oc.get("baseUrl"), &format!("{op}/baseUrl"), true)?;
        check_nonempty_str(oc.get("apiKey"), &format!("{op}/apiKey"), false)?;
        check_nonempty_str(oc.get("apiKeyEnv"), &format!("{op}/apiKeyEnv"), false)?;
    }
    Ok(())
}

/// 기존 `models.yml`을 읽어 스키마 수준으로 검사한다(원본 `readModelsConfig`).
fn read_models_config(path: &Path) -> Result<Map<String, Value>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    let parsed: Value = if path
        .extension()
        .is_some_and(|e| e == "json" || e == "jsonc")
    {
        serde_json::from_str(&text).map_err(|e| e.to_string())?
    } else {
        serde_yaml_ng::from_str(&text).map_err(|e| e.to_string())?
    };
    let root = expect_object(&parsed, "")?;
    check_keys(root, &TOP_KEYS, "")?;
    match root.get("providers") {
        None | Some(Value::Null) => {}
        Some(providers) => {
            let providers = expect_object(providers, "/providers")?;
            for (name, pv) in providers {
                check_provider_config(name, pv)?;
            }
        }
    }
    Ok(root.clone())
}

// ── Bun `YAML.stringify` 모양의 직렬화기 ──────────────────────────────────────

fn yaml_needs_quoting(s: &str) -> bool {
    if s.is_empty() || s != s.trim() {
        return true;
    }
    // YAML로 읽을 때 문자열이 아니게 되는 형태.
    let lower = s.to_lowercase();
    if matches!(
        lower.as_str(),
        "null"
            | "~"
            | "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | ".nan"
            | ".inf"
            | "-.inf"
            | "+.inf"
            | "y"
            | "n"
    ) {
        return true;
    }
    if s.parse::<f64>().is_ok() && !s.is_empty() {
        return true;
    }
    if s.starts_with("0x") || s.starts_with("0o") {
        return true;
    }
    let first = s.chars().next().unwrap_or(' ');
    if "-?:,[]{}#&*!|>'\"%@`".contains(first) || s.starts_with("...") {
        return true;
    }
    s.chars()
        .any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f || c == '\u{feff}')
        || s.contains(": ")
        || s.ends_with(':')
        || s.contains('#')
}

fn yaml_scalar(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if yaml_needs_quoting(s) {
                let escaped: String = s
                    .chars()
                    .flat_map(|c| match c {
                        '"' => vec!['\\', '"'],
                        '\\' => vec!['\\', '\\'],
                        '\n' => vec!['\\', 'n'],
                        '\r' => vec!['\\', 'r'],
                        '\t' => vec!['\\', 't'],
                        c if (c as u32) < 0x20 => format!("\\u{:04x}", c as u32).chars().collect(),
                        c => vec![c],
                    })
                    .collect();
                format!("\"{escaped}\"")
            } else {
                s.clone()
            }
        }
        _ => unreachable!("scalar가 아닌 값"),
    }
}

/// `key_order`로 정렬된 객체를 쓴다(지정되지 않은 키는 기존 순서 뒤에 둔다 — 원본은 strict라 나오지 않는다).
fn order_object(obj: &Map<String, Value>, order: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for key in order {
        if let Some(v) = obj.get(*key) {
            out.insert((*key).to_string(), v.clone());
        }
    }
    for (k, v) in obj {
        if !out.contains_key(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// 공급자 값을 스키마 순서로 정규화한다(zod safeParse가 다시 쓰는 순서).
fn normalize_provider_value(v: &Map<String, Value>) -> Map<String, Value> {
    let mut out = order_object(v, &PROVIDER_KEY_ORDER);
    if let Some(Value::Object(c)) = out.get("compat").cloned() {
        out.insert("compat".to_string(), Value::Object(normalize_compat(&c)));
    }
    if let Some(Value::Object(d)) = out.get("discovery").cloned() {
        let mut d = order_object(&d, &DISCOVERY_KEY_ORDER);
        if let Some(Value::Object(m)) = d.get("apiByModelPrefix").cloned() {
            d.insert("apiByModelPrefix".to_string(), Value::Object(m));
        }
        out.insert("discovery".to_string(), Value::Object(d));
    }
    if let Some(Value::Array(models)) = out.get("models").cloned() {
        let models = models
            .into_iter()
            .map(|m| match m {
                Value::Object(o) => Value::Object(normalize_model_obj(&o, &MODEL_KEY_ORDER)),
                other => other,
            })
            .collect();
        out.insert("models".to_string(), Value::Array(models));
    }
    if let Some(Value::Object(mo)) = out.get("modelOverrides").cloned() {
        let mo = mo
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    match v {
                        Value::Object(o) => {
                            Value::Object(normalize_model_obj(&o, &MODEL_OVERRIDE_KEY_ORDER))
                        }
                        other => other,
                    },
                )
            })
            .collect();
        out.insert("modelOverrides".to_string(), Value::Object(mo));
    }
    if let Some(Value::Object(oc)) = out.get("openaiCompat").cloned() {
        out.insert(
            "openaiCompat".to_string(),
            Value::Object(order_object(&oc, &OPENAI_COMPAT_KEY_ORDER)),
        );
    }
    out
}

fn normalize_model_obj(o: &Map<String, Value>, order: &[&str]) -> Map<String, Value> {
    let mut out = order_object(o, order);
    if let Some(Value::Object(c)) = out.get("compat").cloned() {
        out.insert("compat".to_string(), Value::Object(normalize_compat(&c)));
    }
    if let Some(Value::Object(co)) = out.get("cost").cloned() {
        out.insert(
            "cost".to_string(),
            Value::Object(order_object(&co, &COST_KEY_ORDER)),
        );
    }
    if let Some(Value::Object(t)) = out.get("thinking").cloned() {
        out.insert(
            "thinking".to_string(),
            Value::Object(order_object(&t, &THINKING_KEY_ORDER)),
        );
    }
    out
}

fn normalize_compat(c: &Map<String, Value>) -> Map<String, Value> {
    let mut out = order_object(c, &MODEL_COMPAT_KEY_ORDER);
    if let Some(Value::Object(m)) = out.get("reasoningEffortMap").cloned() {
        out.insert(
            "reasoningEffortMap".to_string(),
            Value::Object(order_object(&m, &EFFORT_MAP_KEY_ORDER)),
        );
    }
    out
}

/// Bun `YAML.stringify` 모양으로 객체를 쓴다(끝 개행 없음).
fn emit_yaml(value: &Map<String, Value>) -> String {
    let mut out = String::new();
    emit_object(&mut out, value, 0);
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

fn emit_object(out: &mut String, obj: &Map<String, Value>, indent: usize) {
    for (k, v) in obj {
        emit_kv(out, indent, k, v);
    }
}

fn emit_kv(out: &mut String, indent: usize, key: &str, v: &Value) {
    let pad = " ".repeat(indent);
    match v {
        Value::Object(o) if o.is_empty() => {
            out.push_str(&format!(
                "{pad}{}: {{}}\n",
                yaml_scalar(&Value::String(key.to_string()))
            ));
        }
        Value::Object(o) => {
            out.push_str(&format!(
                "{pad}{}: \n",
                yaml_scalar(&Value::String(key.to_string()))
            ));
            emit_object(out, o, indent + 2);
        }
        Value::Array(a) if a.is_empty() => {
            out.push_str(&format!(
                "{pad}{}: []\n",
                yaml_scalar(&Value::String(key.to_string()))
            ));
        }
        Value::Array(a) => {
            out.push_str(&format!(
                "{pad}{}: \n",
                yaml_scalar(&Value::String(key.to_string()))
            ));
            emit_array(out, a, indent + 2);
        }
        scalar => {
            out.push_str(&format!(
                "{pad}{}: {}\n",
                yaml_scalar(&Value::String(key.to_string())),
                yaml_scalar(scalar)
            ));
        }
    }
}

fn emit_array(out: &mut String, items: &[Value], indent: usize) {
    for item in items {
        let pad = " ".repeat(indent);
        match item {
            Value::Object(o) => {
                let mut first = true;
                for (k, v) in o {
                    if first {
                        first = false;
                        match v {
                            Value::Object(inner) if !inner.is_empty() => {
                                out.push_str(&format!(
                                    "{pad}- {}: \n",
                                    yaml_scalar(&Value::String(k.clone()))
                                ));
                                emit_object(out, inner, indent + 4);
                            }
                            Value::Object(_) => {
                                out.push_str(&format!(
                                    "{pad}- {}: {{}}\n",
                                    yaml_scalar(&Value::String(k.clone()))
                                ));
                            }
                            Value::Array(inner) if !inner.is_empty() => {
                                out.push_str(&format!(
                                    "{pad}- {}: \n",
                                    yaml_scalar(&Value::String(k.clone()))
                                ));
                                emit_array(out, inner, indent + 4);
                            }
                            Value::Array(_) => {
                                out.push_str(&format!(
                                    "{pad}- {}: []\n",
                                    yaml_scalar(&Value::String(k.clone()))
                                ));
                            }
                            scalar => {
                                out.push_str(&format!(
                                    "{pad}- {}: {}\n",
                                    yaml_scalar(&Value::String(k.clone())),
                                    yaml_scalar(scalar)
                                ));
                            }
                        }
                    } else {
                        emit_kv(out, indent + 2, k, v);
                    }
                }
            }
            scalar => {
                out.push_str(&format!("{pad}- {}\n", yaml_scalar(scalar)));
            }
        }
    }
}

/// 원본 `MODELS_CONFIG_PATH_EXTENSIONS` + `assertModelsConfigPath` + `absoluteConfigPath`.
const MODELS_CONFIG_PATH_EXTENSIONS: [&str; 2] = [".yml", ".yaml"];

fn assert_models_config_path(models_path: &Path) -> Result<(), String> {
    let text = models_path.to_string_lossy();
    if MODELS_CONFIG_PATH_EXTENSIONS.iter().any(|ext| text.ends_with(ext)) {
        return Ok(());
    }
    Err(format!(
        "Models config path must end with {}: {}",
        MODELS_CONFIG_PATH_EXTENSIONS.join(" or "),
        text
    ))
}

fn absolute_config_path(path: PathBuf) -> PathBuf {
    let joined = if path.is_absolute() {
        path
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// 원본 `writeModelsConfig`: 같은 폴더 임시 파일에 쓰고 rename으로 커밋한다.
fn write_models_config(path: &Path, config: &Map<String, Value>) -> Result<(), String> {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory)
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("models.yml");
    let temp = directory.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let text = emit_yaml(config);
    let result = (|| -> Result<(), String> {
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            file.write_all(text.as_bytes())
                .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
            file.sync_all()
                .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
        }
        std::fs::rename(&temp, path)
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
        // 원본은 디렉터리 fsync도 시도한다(못 하는 파일시스템은 무시).
        #[cfg(unix)]
        {
            if let Ok(dir) = std::fs::File::open(directory) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    result
}

// ── 디스커버리 탐침(원본 `probeOpenAIModelsList`) ─────────────────────────────

/// 원본 `normalizeProbeBaseUrl`: 경로가 `/v1`로 안 끝나면 붙인다.
fn normalize_probe_base_url(raw: &str) -> Result<url::Url, String> {
    let mut parsed = url::Url::parse(raw.trim()).map_err(|_| {
        "Model discovery needs a valid absolute base URL before probing.".to_string()
    })?;
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return Err("Model discovery needs an http or https base URL.".to_string());
    }
    if parsed.scheme() == "http" && !gjc_ai::loopback_transport::is_direct_loopback_host(parsed.host_str().unwrap_or_default()) {
        return Err("Model discovery needs https unless the endpoint targets localhost or a loopback address.".to_string());
    }
    let trimmed = parsed.path().trim_end_matches('/').to_string();
    let path = if trimmed.ends_with("/v1") {
        trimmed
    } else {
        format!("{trimmed}/v1")
    };
    parsed.set_path(&path);
    parsed.set_fragment(None);
    Ok(parsed)
}

/// 원본 `redactProbeUrl`: origin + pathname.
fn redact_probe_url(url: &url::Url) -> String {
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

/// 원본 `probeOpenAIModelsList`: `GET {base}/models`를 Bearer로 조회해 정렬된 id 목록을 돌려준다.
fn probe_openai_models_list(
    base_url: &str,
    api_key_env: Option<&str>,
    api_key: Option<&str>,
    env: &CredentialEnv,
) -> Result<Vec<String>, String> {
    let base = normalize_probe_base_url(base_url)?;
    let mut models_url = base.clone();
    let path = format!("{}/models", models_url.path().trim_end_matches('/'));
    models_url.set_path(&path);
    let endpoint = redact_probe_url(&models_url);

    let api_key = if let Some(name) = api_key_env {
        env.get(name).map(|k| k.trim().to_string())
    } else {
        api_key.map(|k| k.trim().to_string())
    };
    let Some(api_key) = api_key.filter(|k| !k.is_empty()) else {
        return Err(if let Some(name) = api_key_env {
            format!(
                "Discovery needs {name} set in the trusted environment before {endpoint} can be probed."
            )
        } else {
            format!("Discovery needs an API key before {endpoint} can be probed.")
        });
    };

    if !gjc_ai::provider_auth_catalog::is_header_compatible_api_key(&api_key) {
        return Err(format!(
            "Model discovery failed for {endpoint}: the API key contains invalid HTTP header characters."
        ));
    }

    let response = if gjc_ai::loopback_transport::is_direct_loopback_endpoint_url(models_url.as_str()) {
        // #8208: 루프백 모델 발견은 주변 프록시(HTTP(S)_PROXY)를 거치지 않고 직접 연결한다.
        let url_str = models_url.as_str().to_string();
        let bearer = format!("Bearer {api_key}");
        let res: Result<(u16, Vec<u8>), String> = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async move {
                let client = gjc_ai::loopback_transport::discovery_client_for_url(&url_str);
                let mut resp = client
                    .get(&url_str)
                    .header("Authorization", bearer)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                let status = resp.status().as_u16();
                let mut body = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                    if body.len().saturating_add(chunk.len()) > 1_000_000 {
                        return Err("response exceeds the size limit".to_string());
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok((status, body))
            })
        })
        .join()
        .map_err(|_| "discovery thread panicked".to_string())
        .and_then(|r| r);
        let (status, body) = res.map_err(|e| {
            if e.contains("크기 한도") || e.contains("size limit") {
                format!("Model discovery failed for {endpoint}: the response exceeds the size limit.")
            } else {
                let scrubbed = e.replace(&api_key, "[redacted]");
                format!("Model discovery failed for {endpoint}: {scrubbed}")
            }
        })?;
        gjc_session::model_manager::HttpResponse::new(status, body)
    } else {
        let http = ReqwestHttp;
        let headers = vec![("Authorization".to_string(), format!("Bearer {api_key}"))];
        http.get(
            models_url.as_str(),
            &headers,
            Duration::from_secs(10),
            Some(1_000_000),
        )
        .map_err(|e| {
            if e.contains("크기 한도") || e.contains("size limit") {
                format!(
                    "Model discovery failed for {endpoint}: the response exceeds the size limit."
                )
            } else {
                let scrubbed = e.replace(&api_key, "[redacted]");
                format!("Model discovery failed for {endpoint}: {scrubbed}")
            }
        })?
    };
    if !(200..300).contains(&response.status) {
        if response.status == 401 || response.status == 403 {
            return Err(format!(
                "Model discovery rejected by {endpoint} (HTTP {}): the credential was rejected; check the API key.",
                response.status
            ));
        }
        return Err(format!(
            "Model discovery failed for {endpoint}: HTTP {}.",
            response.status
        ));
    }
    let payload: Value = serde_json::from_slice(&response.body).map_err(|_| {
        format!("Model discovery failed for {endpoint}: the response was not valid JSON.")
    })?;
    let Some(items) = payload.get("data").and_then(Value::as_array) else {
        return Err(format!(
            "Model discovery failed for {endpoint}: the response was not an OpenAI models list."
        ));
    };
    let mut ids: Vec<String> = items
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .filter(|id| catalog::is_safe_model_id(id))
        .map(|id| id.trim().to_string())
        .collect();
    ids.sort_by(|a, b| locale_compare(a, b));
    Ok(ids)
}

/// 원본 `resolveStoredApiKeyForProbe`: 저장 행의 api_key만 본다(OAuth는 대상 아님).
fn stored_api_key_for_probe(
    paths: &Paths,
    env: &CredentialEnv,
    provider_id: &str,
) -> Option<String> {
    let registry = ModelRegistry::load_with_env(paths, env.clone()).ok()?;
    let storage = storage_provider(provider_id);
    registry
        .stored_credentials()
        .iter()
        .find(|c| c.provider == storage && c.kind == "api_key")
        .and_then(|c| {
            serde_json::from_str::<Value>(&c.data)
                .ok()?
                .get("key")?
                .as_str()
                .and_then(|k| resolve_config_value(k, env))
                .map(|k| k.trim().to_string())
        })
        .filter(|k| !k.is_empty())
}

/// 원본 `addApiCompatibleProvider`. `!` 명령·리터럴 `--api-key`는 슬래시 경로에서 도달하지 않아
/// 자격 저장소 쓰기는 없다(리터럴이면 `credentialSource`가 `literal`로 표시만 된다).
pub fn add_api_compatible_provider(
    input: &AddInput,
    paths: &Paths,
    env: &CredentialEnv,
) -> Result<SetupResult, String> {
    let validated = validate_setup_input(input)?;
    // 상대 `--models-path`를 한 번 절대 경로로 풀어 잠금·읽기·쓰기가 같은 파일을 가리키게 한다.
    let models_path = absolute_config_path(input.models_path.clone().unwrap_or_else(|| paths.models_yml()));
    assert_models_config_path(&models_path)?;
    let existing = read_models_config(&models_path)?;
    if provider_present(&existing, &validated.provider_id) && !input.force {
        return Err(format!(
            "Provider '{}' already exists. Use --force to replace it.",
            validated.provider_id
        ));
    }
    // 원본: `--discover`+모델 없음+프리셋 아님이면 쓰기 전 끝점을 두드린다(중복 검사 다음).
    if validated
        .discovery
        .as_ref()
        .and_then(|d| d.get("type"))
        .and_then(Value::as_str)
        == Some("openai-models-list")
        && validated.models.is_empty()
        && validated.preset.is_none()
    {
        let stored_key = if input.force {
            stored_api_key_for_probe(paths, env, &validated.provider_id)
        } else {
            None
        };
        let probed = probe_openai_models_list(
            &validated.base_url,
            if stored_key.is_none() {
                Some(validated.api_key.as_str())
            } else {
                None
            },
            stored_key.as_deref(),
            env,
        )?;
        if probed.is_empty() {
            return Err(format!(
                "Model discovery for '{}' returned no models; add --model <id> or fix the endpoint catalog.",
                validated.provider_id
            ));
        }
    }
    // 공급자 값(스키마 키 순서는 normalize_provider_value가 적용한다).
    let mut provider = Map::new();
    provider.insert(
        "baseUrl".to_string(),
        Value::String(validated.base_url.clone()),
    );
    provider.insert("api".to_string(), Value::String(validated.api.to_string()));
    provider.insert("auth".to_string(), Value::String("apiKey".to_string()));
    if !validated.models.is_empty() {
        let models = validated
            .models
            .iter()
            .map(|id| {
                let mut m = Map::new();
                m.insert("id".to_string(), Value::String(id.clone()));
                if let Some((_, api)) = validated.model_api.iter().find(|(k, _)| k == id) {
                    m.insert("api".to_string(), Value::String(api.clone()));
                }
                Value::Object(m)
            })
            .collect();
        provider.insert("models".to_string(), Value::Array(models));
    }
    if let Some(c) = &validated.compat {
        provider.insert("compat".to_string(), Value::Object(c.clone()));
    }
    if let Some(d) = &validated.discovery {
        provider.insert("discovery".to_string(), Value::Object(d.clone()));
    }
    provider.insert(
        "apiKeyEnv".to_string(),
        Value::String(validated.api_key.clone()),
    );

    // 원본 `withFileLock` 안의 다시 읽기·중복 검사·병합·쓰기.
    let provider_id = validated.provider_id.clone();
    let forced = input.force;
    gjc_sdk_state::file_lock::with_file_lock(
        &models_path,
        &gjc_sdk_state::file_lock::FileLockOptions::default(),
        || -> Result<(), String> {
            let current = read_models_config(&models_path)?;
            if provider_present(&current, &provider_id) && !forced {
                return Err(format!(
                    "Provider '{provider_id}' already exists. Use --force to replace it."
                ));
            }
            let mut next = order_object(&current, &TOP_KEYS);
            let mut providers = next
                .get("providers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            providers.insert(
                provider_id.clone(),
                Value::Object(normalize_provider_value(&provider)),
            );
            next.insert("providers".to_string(), Value::Object(providers));
            write_models_config(&models_path, &next)
        },
    )
    .map_err(|e| e.message)??;

    Ok(SetupResult {
        provider_id: validated.provider_id,
        compatibility: validated.compatibility,
        api: validated.api.to_string(),
        base_url: validated.base_url,
        model_ids: validated.models,
        models_path,
        credential_source: validated.credential_source,
        discovery_enabled: validated.discovery.is_some(),
        discovery_type: validated
            .discovery
            .and_then(|d| d.get("type").and_then(Value::as_str).map(str::to_string)),
        preset: validated.preset.map(|p| p.id.clone()),
        preset_name: validated.preset.map(|p| p.name.clone()),
    })
}

fn provider_present(config: &Map<String, Value>, provider_id: &str) -> bool {
    config
        .get("providers")
        .and_then(Value::as_object)
        .is_some_and(|p| p.contains_key(provider_id))
}

/// 원본 `formatProviderSetupResult`.
pub fn format_setup_result(result: &SetupResult) -> String {
    let mut lines = vec![format!(
        "Provider '{}' configured as {}-compatible.",
        result.provider_id, result.compatibility
    )];
    if let Some(name) = &result.preset_name {
        lines.push(format!("Preset: {name}"));
    }
    lines.push(format!(
        "Models: {}",
        if !result.model_ids.is_empty() {
            result.model_ids.join(", ")
        } else if result.discovery_enabled {
            "discovered automatically".to_string()
        } else {
            "(none)".to_string()
        }
    ));
    if result.discovery_enabled {
        lines.push(
            if result.discovery_type.as_deref() == Some("openai-models-list") {
                "Discovery: live OpenAI /v1/models catalog".to_string()
            } else {
                format!(
                    "Discovery: live {} catalog",
                    result.discovery_type.as_deref().unwrap_or("provider")
                )
            },
        );
    }
    lines.push(format!("Base URL: {}", result.base_url));
    lines.push(format!(
        "API key: {}",
        if result.credential_source == "env" {
            "*** (environment variable)".to_string()
        } else {
            "***".to_string()
        }
    ));
    lines.push(format!("Config: {}", result.models_path.display()));
    lines.join("\n")
}

/// 원본 `reloadAndRefreshDiscoveryCatalog`의 회복 힌트 부분. 이 재구현은 레지스트리의
// 공급자별 디스커버리 상태가 없어, 쓰기가 끝난 뒤 같은 탐침을 다시 돌려 성공 여부로 판정한다
// (괄호 안 상세 문구는 레지스트리 상태 오류가 아니라 탐침 오류다).
pub fn discovery_recovery_hint(result: &SetupResult, env: &CredentialEnv) -> Option<String> {
    if !result.discovery_enabled || result.preset.is_some() {
        return None;
    }
    // 방금 쓴 설정에서 apiKeyEnv 이름을 다시 읽는다(env 출처만 슬래시 경로에 도달한다).
    let api_key_env = std::fs::read_to_string(&result.models_path)
        .ok()
        .and_then(|t| serde_yaml_ng::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v.get("providers")?
                .get(&result.provider_id)?
                .get("apiKeyEnv")?
                .as_str()
                .map(str::to_string)
        });
    let probe = probe_openai_models_list(&result.base_url, api_key_env.as_deref(), None, env);
    match probe {
        Ok(_) => None,
        Err(detail) => Some(format!(
            "Live catalog unavailable ({detail}); the provider is saved and will populate on the next online refresh. To pin models now, re-add with --force --model <id> (the provider already exists)."
        )),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// `/provider status`(원본 `buildProviderAuthStatusText`)
// ─────────────────────────────────────────────────────────────────────────────

const MAX_STATUS_VALUE_WIDTH: usize = 120;

/// 원본 `resolveOAuthStorageProvider`.
fn storage_provider(provider: &str) -> &str {
    if provider == "openai-codex-device" {
        "openai-codex"
    } else {
        provider
    }
}

/// 원본 `displayStatusValue`(`replaceTabs`+`sanitizeDisplayLine`+U+2028/9 치환+120열 말줄임).
fn display_status_value(value: &str) -> String {
    let safe = gjc_tui::utils::replace_tabs(&gjc_tui::autocomplete::sanitize_display_line(value))
        .replace(['\u{2028}', '\u{2029}'], " ")
        .trim()
        .to_string();
    let trimmed = gjc_tui::utils::truncate_to_width(
        &safe,
        MAX_STATUS_VALUE_WIDTH,
        gjc_tui::text::Ellipsis::Unicode,
        false,
    )
    .trim()
    .to_string();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed
    }
}

#[derive(Clone, Debug, PartialEq)]
enum SourceKind {
    ApiKey,
    OAuth,
}

#[derive(Clone, Debug, PartialEq)]
enum SourceLayer {
    RuntimeOverride,
    Config,
    Stored,
    Environment,
    Fallback,
    Pending,
}

#[derive(Clone, Debug)]
struct CredentialSource {
    kind: SourceKind,
    layer: SourceLayer,
    label: String,
}

/// 원본 `ConfigApiKeySource`.
#[derive(Clone, Debug)]
enum ConfigSource {
    Environment { name: String, provider: String },
    ModelsYml { provider: String },
}

/// 원본 `EnvApiKeyCredentialSource`.
#[derive(Clone, Debug)]
enum EnvSource {
    Environment { name: String },
    GoogleAdc { source: &'static str },
    Aws { source: &'static str },
}

/// 저장 행의 `!` 키 사용 가능성(원본 `getStoredApiKeyUsability`). `None`은 "아직 모름"이다.
/// 여기서는 명령을 실행하지 않고 `!`이면 항상 `None`으로 둔다.
fn stored_key_usability(cred: &gjc_session::sqlite_ro::StoredCredential) -> Option<bool> {
    let key = serde_json::from_str::<Value>(&cred.data)
        .ok()
        .and_then(|v| v.get("key")?.as_str().map(str::to_string));
    match key {
        Some(k) if k.starts_with('!') => None,
        Some(_) => Some(true),
        None => None,
    }
}

fn stored_key_is_command(cred: &gjc_session::sqlite_ro::StoredCredential) -> bool {
    serde_json::from_str::<Value>(&cred.data)
        .ok()
        .and_then(|v| v.get("key")?.as_str().map(str::to_string))
        .is_some_and(|k| k.starts_with('!'))
}

fn oauth_label(cred: &gjc_session::sqlite_ro::StoredCredential) -> String {
    if cred.kind != "oauth" {
        return format!("OAuth (stored credential id:{})", cred.id);
    }
    let account = serde_json::from_str::<Value>(&cred.data)
        .ok()
        .and_then(|v| {
            v.get("accountId")
                .or_else(|| v.get("email"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    match account {
        Some(a) => format!("OAuth (account {})", display_status_value(&a)),
        None => format!("OAuth (stored credential id:{})", cred.id),
    }
}

fn environment_credential_label(name: &str) -> String {
    let safe_name = display_status_value(name);
    if name.ends_with("_API_KEY") {
        return format!("API key (env {safe_name})");
    }
    if name.contains("OAUTH") || name.contains("ACCESS_TOKEN") {
        return format!("OAuth token (env {safe_name})");
    }
    format!("environment credential (env {safe_name})")
}

fn environment_source_label(source: &EnvSource) -> String {
    match source {
        EnvSource::Environment { name } => environment_credential_label(name),
        EnvSource::GoogleAdc { source } => match *source {
            "explicit-file" => "Google ADC (env GOOGLE_APPLICATION_CREDENTIALS)".to_string(),
            "default-file" => "Google ADC (default credentials file)".to_string(),
            _ => "Google ADC (metadata server)".to_string(),
        },
        EnvSource::Aws { source } => match *source {
            "bearer-token" => "AWS bearer token (env AWS_BEARER_TOKEN_BEDROCK)".to_string(),
            "environment-credentials" => "AWS environment credentials".to_string(),
            "profile" => "AWS profile credentials".to_string(),
            _ => "AWS instance profile credentials".to_string(),
        },
    }
}

fn config_source_label(source: &ConfigSource, include_provider: bool) -> String {
    match source {
        ConfigSource::Environment { name, .. } => {
            format!("API key (env {})", display_status_value(name))
        }
        ConfigSource::ModelsYml { provider } if include_provider => {
            format!("API key (models.yml {})", display_status_value(provider))
        }
        ConfigSource::ModelsYml { .. } => "API key (models.yml)".to_string(),
    }
}

/// 원본 `configSourcesVaryByAlias`.
fn config_sources_vary_by_alias(sources: &[ConfigSource]) -> bool {
    let mut by_provider: HashMap<&str, BTreeSet<String>> = HashMap::new();
    for source in sources {
        let (provider, identity) = match source {
            ConfigSource::Environment { name, provider } => {
                (provider.as_str(), format!("environment:{name}"))
            }
            ConfigSource::ModelsYml { provider } => {
                (provider.as_str(), format!("models-yml:{provider}"))
            }
        };
        by_provider.entry(provider).or_default().insert(identity);
    }
    let signatures: HashSet<String> = by_provider
        .values()
        .map(|ids| ids.iter().cloned().collect::<Vec<_>>().join("\u{0}"))
        .collect();
    signatures.len() > 1
}

fn add_source(sources: &mut Vec<CredentialSource>, source: CredentialSource) {
    if !sources
        .iter()
        .any(|s| s.kind == source.kind && s.layer == source.layer && s.label == source.label)
    {
        sources.push(source);
    }
}

/// models.yml `providers` 원본 맵에서 공급자(별칭 정규화 후)의 설정 키 출처
/// (원본 `getProviderConfigApiKeySources`).
fn config_api_key_sources(
    providers_yml: &Map<String, Value>,
    provider: &str,
    env: &CredentialEnv,
) -> Vec<ConfigSource> {
    let mut sources: Vec<ConfigSource> = Vec::new();
    let mut add = |configured: &str, api_key: Option<&str>, api_key_env: Option<&str>| {
        if let Some(key) = api_key {
            if env.get(key).is_some() {
                sources.push(ConfigSource::Environment {
                    name: key.to_string(),
                    provider: configured.to_string(),
                });
            } else {
                sources.push(ConfigSource::ModelsYml {
                    provider: configured.to_string(),
                });
            }
            return;
        }
        if let Some(name) = api_key_env
            && env.get(name).is_some()
        {
            sources.push(ConfigSource::Environment {
                name: name.to_string(),
                provider: configured.to_string(),
            });
        }
    };
    for (configured, pv) in providers_yml {
        if storage_provider(configured) != provider {
            continue;
        }
        let Some(o) = pv.as_object() else { continue };
        add(
            configured,
            o.get("apiKey").and_then(Value::as_str),
            o.get("apiKeyEnv").and_then(Value::as_str),
        );
        if let Some(oc) = o.get("openaiCompat").and_then(Value::as_object) {
            add(
                configured,
                oc.get("apiKey").and_then(Value::as_str),
                oc.get("apiKeyEnv").and_then(Value::as_str),
            );
        }
    }
    // 원본 마지막 필터: environment 출처는 (name, provider)로 중복 제거.
    let mut out: Vec<ConfigSource> = Vec::new();
    for source in sources {
        let dup = match &source {
            ConfigSource::Environment { name, provider } => out.iter().any(|s| matches!(s, ConfigSource::Environment { name: n, provider: p } if n == name && p == provider)),
            ConfigSource::ModelsYml { .. } => false,
        };
        if !dup {
            out.push(source);
        }
    }
    out
}

fn is_valid_bedrock_bearer(token: &str) -> bool {
    !token.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

fn no_control(s: &str) -> bool {
    !s.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// 원본 `getEnvApiKeyCredentialSources`(공급자별 환경 출처 열거 — 설정된 변수만).
fn env_credential_sources(provider: &str, env: &CredentialEnv, home: &Path) -> Vec<EnvSource> {
    let mut sources: Vec<EnvSource> = Vec::new();
    for name in models::provider_env_names(provider) {
        let Some(value) = env.get(name) else { continue };
        if provider == "kiro"
            && *name == "KIRO_API_KEY"
            && !(value.trim().starts_with("ksk_") && no_control(&value))
        {
            continue;
        }
        if provider == "amazon-bedrock" && *name == "AWS_BEARER_TOKEN_BEDROCK" {
            if !is_valid_bedrock_bearer(&value) {
                continue;
            }
            sources.push(EnvSource::Aws {
                source: "bearer-token",
            });
            continue;
        }
        sources.push(EnvSource::Environment {
            name: (*name).to_string(),
        });
    }
    if provider == "google-vertex" {
        let project = env
            .get("GOOGLE_CLOUD_PROJECT")
            .or_else(|| env.get("GCLOUD_PROJECT"));
        let location = env.get("GOOGLE_CLOUD_LOCATION");
        if project.is_some()
            && location.as_deref().is_some_and(is_valid_vertex_location)
            && let Some(source) = vertex_credential_source(env, home)
        {
            sources.push(source);
        }
    } else if provider == "amazon-bedrock" {
        if env
            .get("AWS_BEARER_TOKEN_BEDROCK")
            .is_some_and(|t| !is_valid_bedrock_bearer(&t))
        {
            return sources;
        }
        if env.get("AWS_ACCESS_KEY_ID").is_some() && env.get("AWS_SECRET_ACCESS_KEY").is_some() {
            sources.push(EnvSource::Aws {
                source: "environment-credentials",
            });
        }
        if has_resolvable_aws_profile(env, home) {
            sources.push(EnvSource::Aws { source: "profile" });
        }
        // 인스턴스 프로파일(169.254.169.254 탐침)은 네트워크가 필요해 제외한다(머리말 참고).
    }
    sources
}

fn is_valid_vertex_location(location: &str) -> bool {
    !location.is_empty()
        && location
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// 원본 `getVertexCredentialSource`의 파일 출처 부분(메타데이터 서버·토큰 캐시 제외).
fn vertex_credential_source(env: &CredentialEnv, home: &Path) -> Option<EnvSource> {
    if let Some(path) = env.get("GOOGLE_APPLICATION_CREDENTIALS") {
        return adc_file_supported(Path::new(&path), env).then_some(EnvSource::GoogleAdc {
            source: "explicit-file",
        });
    }
    let user = home.join(".config/gcloud/application_default_credentials.json");
    adc_file_supported(&user, env).then_some(EnvSource::GoogleAdc {
        source: "default-file",
    })
}

/// ADC 파일이 지원되는 자격 JSON인가(원본 `isSupportedAdcFileCredentials`+`isAvailableAdcFileCredentialSource`의 근사).
fn adc_file_supported(path: &Path, env: &CredentialEnv) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    match v.get("type").and_then(Value::as_str) {
        Some("service_account") | Some("authorized_user") => true,
        Some("external_account") => {
            let source = v.get("credential_source");
            if source.and_then(|s| s.get("executable")).is_some() {
                return env
                    .get("GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES")
                    .as_deref()
                    == Some("1");
            }
            if let Some(file) = source.and_then(|s| s.get("file")).and_then(Value::as_str) {
                return Path::new(file).is_file();
            }
            true
        }
        _ => false,
    }
}

/// `~/.aws/{credentials,config}`를 읽어 INI 단면으로 나눈다(원본 `readAwsIniSync`의 근사).
fn read_aws_ini(path: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    let mut section = String::from("default");
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            if let Some(rest) = section.strip_prefix("profile ") {
                section = rest.trim().to_string();
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let entry = out
            .entry(section.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(o) = entry.as_object_mut() {
            o.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
        }
    }
    out
}

/// 원본 `hasResolvableAwsProfileSource`(파일 지문 캐시 없는 단순판).
fn has_resolvable_aws_profile(env: &CredentialEnv, home: &Path) -> bool {
    let profile = env
        .get("AWS_PROFILE")
        .or_else(|| env.get("AWS_DEFAULT_PROFILE"))
        .unwrap_or_else(|| "default".to_string());
    let credentials_path = env
        .get("AWS_SHARED_CREDENTIALS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".aws/credentials"));
    let config_path = env
        .get("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".aws/config"));
    let credentials = read_aws_ini(&credentials_path);
    let config = read_aws_ini(&config_path);
    let merged = |key: &str| -> Option<String> {
        config
            .get(&profile)
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                credentials
                    .get(&profile)
                    .and_then(|s| s.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
    };
    if merged("aws_access_key_id").is_some() && merged("aws_secret_access_key").is_some() {
        return true;
    }
    if merged("sso_account_id").is_some() && merged("sso_role_name").is_some() {
        if merged("sso_start_url").is_some() && merged("sso_region").is_some() {
            return true;
        }
        if let Some(session) = merged("sso_session") {
            let session_section = config.get(&format!("sso-session:{session}"));
            if session_section
                .is_some_and(|s| s.get("sso_start_url").is_some() && s.get("sso_region").is_some())
            {
                return true;
            }
        }
    }
    merged("credential_process").is_some()
}

/// 원본 `storedApiKeySource`.
fn stored_api_key_source(
    provider: &str,
    entries: &[gjc_session::sqlite_ro::StoredCredential],
    row_id: Option<i64>,
) -> Option<(SourceLayer, String)> {
    let api_keys: Vec<&gjc_session::sqlite_ro::StoredCredential> =
        entries.iter().filter(|e| e.kind == "api_key").collect();
    if let Some(selected) = row_id.and_then(|id| api_keys.iter().find(|e| e.id == id)) {
        if stored_key_is_command(selected) && stored_key_usability(selected) != Some(true) {
            let label = if stored_key_usability(selected) == Some(false) {
                "API key (stored credential; retry pending)"
            } else {
                "API key (stored credential; usability pending)"
            };
            return Some((SourceLayer::Pending, label.to_string()));
        }
        return Some((
            SourceLayer::Stored,
            format!("API key (stored credential id:{})", selected.id),
        ));
    }
    if api_keys
        .iter()
        .any(|e| stored_key_is_command(e) && stored_key_usability(e).is_none())
    {
        return Some((
            SourceLayer::Pending,
            "API key (stored credential; usability pending)".to_string(),
        ));
    }
    if api_keys
        .iter()
        .any(|e| stored_key_is_command(e) && stored_key_usability(e) == Some(false))
    {
        return Some((
            SourceLayer::Pending,
            "API key (stored credential; retry pending)".to_string(),
        ));
    }
    let usable: Vec<&&gjc_session::sqlite_ro::StoredCredential> = api_keys
        .iter()
        .filter(|e| stored_key_usability(e) != Some(false))
        .collect();
    if usable.len() == 1 {
        return Some((
            SourceLayer::Stored,
            format!("API key (stored credential id:{})", usable[0].id),
        ));
    }
    if usable.len() > 1 {
        return Some((
            SourceLayer::Pending,
            "API key (stored credential; selection pending)".to_string(),
        ));
    }
    let _ = provider;
    None
}

/// 원본 `collectSources`(bedrock-만 갈래 포함).
fn collect_sources(
    entries: &[gjc_session::sqlite_ro::StoredCredential],
    config_sources: &[ConfigSource],
    environment_sources: &[EnvSource],
    uses_bedrock_resolver: bool,
    runtime_override: bool,
) -> Vec<CredentialSource> {
    let mut sources = Vec::new();
    if uses_bedrock_resolver {
        for source in environment_sources {
            add_source(
                &mut sources,
                CredentialSource {
                    kind: SourceKind::ApiKey,
                    layer: SourceLayer::Environment,
                    label: environment_source_label(source),
                },
            );
        }
        return sources;
    }
    for entry in entries {
        if entry.kind == "oauth" {
            add_source(
                &mut sources,
                CredentialSource {
                    kind: SourceKind::OAuth,
                    layer: SourceLayer::Stored,
                    label: oauth_label(entry),
                },
            );
        } else {
            if stored_key_usability(entry) == Some(false) {
                continue;
            }
            add_source(
                &mut sources,
                CredentialSource {
                    kind: SourceKind::ApiKey,
                    layer: SourceLayer::Stored,
                    label: format!("API key (stored credential id:{})", entry.id),
                },
            );
        }
    }
    if runtime_override {
        add_source(
            &mut sources,
            CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::RuntimeOverride,
                label: "API key (runtime override)".to_string(),
            },
        );
    }
    // 확장 등록 런타임 공급자 키(원본 `hasRuntimeProviderApiKey`)는 이 재구현에 없다.
    for source in config_sources {
        add_source(
            &mut sources,
            CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::Config,
                label: config_source_label(source, false),
            },
        );
    }
    for source in environment_sources {
        add_source(
            &mut sources,
            CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::Environment,
                label: environment_source_label(source),
            },
        );
    }
    sources
}

/// 원본 `activeSource`의 OAuth 갈래.
fn active_oauth_source(
    provider: &str,
    entries: &[gjc_session::sqlite_ro::StoredCredential],
) -> CredentialSource {
    let pins = auth_store::pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let prefs = auth_store::preferences()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session = auth_store::session_rows()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let storage = storage_provider(provider);
    let pinned = pins
        .get(storage)
        .copied()
        .filter(|id| entries.iter().any(|e| e.id == *id && e.kind == "oauth"));
    let session_row = session.get(storage).copied();
    let preferred = prefs
        .get(storage)
        .copied()
        .filter(|id| entries.iter().any(|e| e.id == *id && e.kind == "oauth"));
    let row_id = pinned.or(session_row).or(preferred);
    if let Some(selected) = row_id.and_then(|id| entries.iter().find(|e| e.id == id)) {
        // 원본 조건 `pinned == rowId || isCredentialAvailable(...)`: 이 재구현은 읽는 행이
        // 모두 비활성이 아닌 행이라 이용 가능 검사는 항상 참이다.
        if selected.kind == "oauth" {
            return CredentialSource {
                kind: SourceKind::OAuth,
                layer: SourceLayer::Stored,
                label: oauth_label(selected),
            };
        }
    }
    let oauth_entries: Vec<&gjc_session::sqlite_ro::StoredCredential> =
        entries.iter().filter(|e| e.kind == "oauth").collect();
    if oauth_entries.len() == 1 {
        return CredentialSource {
            kind: SourceKind::OAuth,
            layer: SourceLayer::Stored,
            label: oauth_label(oauth_entries[0]),
        };
    }
    CredentialSource {
        kind: SourceKind::OAuth,
        layer: SourceLayer::Pending,
        label: if oauth_entries.len() > 1 {
            "OAuth (account selection pending)".to_string()
        } else {
            "OAuth (account unavailable)".to_string()
        },
    }
}

/// 원본 `activeSource`의 api_key 갈래.
#[allow(clippy::too_many_arguments)]
fn active_api_key_source(
    provider: &str,
    entries: &[gjc_session::sqlite_ro::StoredCredential],
    config_sources: &[ConfigSource],
    environment_sources: &[EnvSource],
    uses_bedrock_resolver: bool,
    runtime_override: bool,
) -> CredentialSource {
    if uses_bedrock_resolver {
        return match environment_sources.first() {
            Some(source) => CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::Environment,
                label: environment_source_label(source),
            },
            None => CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::Pending,
                label: "AWS credentials unavailable".to_string(),
            },
        };
    }
    if runtime_override {
        return CredentialSource {
            kind: SourceKind::ApiKey,
            layer: SourceLayer::RuntimeOverride,
            label: "API key (runtime override)".to_string(),
        };
    }
    let storage = storage_provider(provider);
    let has_literal = config_sources
        .iter()
        .any(|s| matches!(s, ConfigSource::ModelsYml { .. }));
    if !config_sources.is_empty() {
        if !has_literal {
            let row_id = prospective_api_key_row_id(storage, entries);
            if let Some((layer, label)) = stored_api_key_source(storage, entries, row_id) {
                return CredentialSource {
                    kind: SourceKind::ApiKey,
                    layer,
                    label,
                };
            }
        }
        return CredentialSource {
            kind: SourceKind::ApiKey,
            layer: SourceLayer::Config,
            label: if config_sources_vary_by_alias(config_sources) {
                "API key (models.yml; source varies by provider alias)".to_string()
            } else {
                config_source_label(&config_sources[0], false)
            },
        };
    }
    let selected_row = auth_store::pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(storage)
        .copied();
    if let Some(id) = selected_row
        && entries
            .iter()
            .any(|e| e.id == id && e.kind == "api_key" && stored_key_usability(e) == Some(false))
    {
        return CredentialSource {
            kind: SourceKind::ApiKey,
            layer: SourceLayer::Pending,
            label: "API key (selected credential unavailable)".to_string(),
        };
    }
    let row_id = prospective_api_key_row_id(storage, entries);
    if let Some((layer, label)) = stored_api_key_source(storage, entries, row_id) {
        return CredentialSource {
            kind: SourceKind::ApiKey,
            layer,
            label,
        };
    }
    if let Some(source) = environment_sources.first() {
        return CredentialSource {
            kind: SourceKind::ApiKey,
            layer: SourceLayer::Environment,
            label: environment_source_label(source),
        };
    }
    CredentialSource {
        kind: SourceKind::ApiKey,
        layer: SourceLayer::Fallback,
        label: "API key (configured)".to_string(),
    }
}

/// 원본 `getProspectiveApiKeyCredentialRowId`의 근사: 고정 행이 api_key이고 `!`이 아니면 그 행,
// 아니면 세션 회전 순서의 첫 api_key 행(`!`이면 `None`).
fn prospective_api_key_row_id(
    storage: &str,
    entries: &[gjc_session::sqlite_ro::StoredCredential],
) -> Option<i64> {
    let pins = auth_store::pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(id) = pins.get(storage).copied()
        && let Some(row) = entries.iter().find(|e| e.id == id && e.kind == "api_key")
    {
        if stored_key_is_command(row) && stored_key_usability(row) != Some(true) {
            return None;
        }
        return Some(id);
    }
    let mut rows: Vec<&gjc_session::sqlite_ro::StoredCredential> =
        entries.iter().filter(|e| e.kind == "api_key").collect();
    auth_store::rotate_for_session(&mut rows);
    rows.sort_by_key(|e| stored_key_is_command(e) as usize);
    let candidate = rows.first()?;
    if stored_key_is_command(candidate) && stored_key_usability(candidate) != Some(true) {
        return None;
    }
    Some(candidate.id)
}

/// models.yml `providers` 맵을 읽는다(없으면 빈 맵). 잘못된 파일은 빈 맵으로 둔다.
fn providers_yml(paths: &Paths) -> Map<String, Value> {
    std::fs::read_to_string(paths.models_yml())
        .ok()
        .and_then(|t| serde_yaml_ng::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("providers").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

/// 원본 `buildProviderAuthStatusText`. `runtime_key_provider`는 `--api-key`가 걸린 공급자
// (원본 `authStorage.hasRuntimeApiKey`).
pub fn build_status_text(
    paths: &Paths,
    env: &CredentialEnv,
    runtime_key_provider: Option<&str>,
) -> String {
    let home = paths.home().to_path_buf();
    let Ok(registry) = ModelRegistry::load_with_env(paths, env.clone()) else {
        return "No configured provider credentials.".to_string();
    };
    let providers_yml = providers_yml(paths);
    let snapshot = registry.stored_credentials();
    let stored_providers: HashSet<&str> = snapshot
        .iter()
        .map(|e| storage_provider(&e.provider))
        .collect();

    // 모델 API 집합(경로 판정용).
    let mut provider_apis: HashMap<String, HashSet<&str>> = HashMap::new();
    for model in registry.all() {
        provider_apis
            .entry(storage_provider(&model.provider).to_string())
            .or_default()
            .insert(model.api.as_str());
    }
    let mut bedrock_route: HashSet<String> = HashSet::new();
    let mut bedrock_only: HashSet<String> = HashSet::new();
    let mut vertex_route: HashSet<String> = HashSet::new();
    for (provider, apis) in &provider_apis {
        if apis.contains("google-vertex") {
            vertex_route.insert(provider.clone());
        }
        if !apis.contains("bedrock-converse-stream") {
            continue;
        }
        bedrock_route.insert(provider.clone());
        if apis.len() == 1 {
            bedrock_only.insert(provider.clone());
        }
    }
    if !provider_apis.contains_key("google-vertex") {
        vertex_route.insert("google-vertex".to_string());
    }
    if !provider_apis.contains_key("amazon-bedrock") {
        bedrock_route.insert("amazon-bedrock".to_string());
        bedrock_only.insert("amazon-bedrock".to_string());
    }

    let vertex_sources = env_credential_sources("google-vertex", env, &home);
    let bedrock_sources = env_credential_sources("amazon-bedrock", env, &home);

    let mut provider_ids: HashSet<String> = HashSet::new();
    for model in registry.all() {
        provider_ids.insert(storage_provider(&model.provider).to_string());
    }
    for name in providers_yml.keys() {
        provider_ids.insert(storage_provider(name).to_string());
    }
    for id in stored_providers.iter() {
        provider_ids.insert((*id).to_string());
    }
    for id in SERVICE_PROVIDER_IDS {
        provider_ids.insert(storage_provider(id).to_string());
    }

    let runtime_key = runtime_key_provider.map(storage_provider);
    let providers: Vec<String> = provider_ids
        .into_iter()
        .filter(|provider| {
            if stored_providers.contains(provider.as_str()) {
                return true;
            }
            if vertex_route.contains(provider) {
                return !vertex_sources.is_empty()
                    || !config_api_key_sources(&providers_yml, provider, env).is_empty()
                    || runtime_key == Some(provider.as_str());
            }
            if bedrock_route.contains(provider) {
                return !bedrock_sources.is_empty() || registry.has_auth(provider);
            }
            registry.has_auth(provider) || runtime_key == Some(provider.as_str())
        })
        .collect();
    let mut providers = providers;
    providers.sort_by(|a, b| locale_compare(a, b));
    if providers.is_empty() {
        return "No configured provider credentials.".to_string();
    }

    let mut lines = vec!["Provider credentials (active source per provider):".to_string()];
    for provider in &providers {
        let entries: Vec<gjc_session::sqlite_ro::StoredCredential> = snapshot
            .iter()
            .filter(|e| storage_provider(&e.provider) == provider)
            .cloned()
            .collect();
        let config_sources = config_api_key_sources(&providers_yml, provider, env);
        let uses_bedrock = bedrock_only.contains(provider);
        let has_bedrock_route = bedrock_route.contains(provider);
        let environment_sources: Vec<EnvSource> = if vertex_route.contains(provider) {
            vertex_sources.clone()
        } else if uses_bedrock {
            bedrock_sources.clone()
        } else {
            env_credential_sources(provider, env, &home)
        };
        let runtime_override = runtime_key == Some(provider.as_str());
        let active_type = effective_credential_type(
            provider,
            &entries,
            &config_sources,
            &environment_sources,
            runtime_override,
        );
        let sources = collect_sources(
            &entries,
            &config_sources,
            &environment_sources,
            uses_bedrock,
            runtime_override,
        );

        let session_credential_unavailable = auth_store::unavailable_pin(storage_provider(provider)).is_some();
        let mut active: Option<CredentialSource> = if uses_bedrock {
            Some(active_api_key_source(
                provider,
                &entries,
                &config_sources,
                &environment_sources,
                true,
                runtime_override,
            ))
        } else if active_type == Some(SourceKind::OAuth) {
            Some(active_oauth_source(provider, &entries))
        } else if active_type == Some(SourceKind::ApiKey) {
            Some(active_api_key_source(
                provider,
                &entries,
                &config_sources,
                &environment_sources,
                false,
                runtime_override,
            ))
        } else {
            environment_sources.first().map(|source| CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::Environment,
                label: environment_source_label(source),
            })
        };
        // `e4fcb26802`(#8013): 오직 런타임 키나 `models.yml` 리터럴 키만 사용 불가 고정(pin)을 이긴다.
        // `apiKeyEnv` 덮어쓰기는 getApiKey/peekApiKey에서 사용 불가 고정에 밀리므로 env 이름을 표시하지 않는다.
        let has_literal_config = config_sources
            .iter()
            .any(|s| matches!(s, ConfigSource::ModelsYml { .. }));
        let override_precedes_unavailable_pin = active
            .as_ref()
            .is_some_and(|a| a.layer == SourceLayer::RuntimeOverride)
            || has_literal_config;
        if !uses_bedrock && session_credential_unavailable && !override_precedes_unavailable_pin {
            active = Some(CredentialSource {
                kind: SourceKind::ApiKey,
                layer: SourceLayer::Pending,
                label: "selected credential unavailable".to_string(),
            });
        }

        for line in gjc_tui::utils::wrap_text_with_ansi(
            &format!(
                "{}: {}",
                display_status_value(provider),
                active
                    .as_ref()
                    .map(|a| a.label.as_str())
                    .unwrap_or("credential source unavailable")
            ),
            MAX_STATUS_VALUE_WIDTH,
        ) {
            lines.push(line);
        }

        let varies = active
            .as_ref()
            .is_some_and(|a| a.layer == SourceLayer::Config)
            && config_sources_vary_by_alias(&config_sources);
        if varies {
            let configured_sources: BTreeSet<String> = config_sources
                .iter()
                .map(|s| config_source_label(s, true))
                .collect();
            for line in gjc_tui::utils::wrap_text_with_ansi(
                &format!(
                    "  configured sources: {}",
                    configured_sources
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                MAX_STATUS_VALUE_WIDTH,
            ) {
                lines.push(line);
            }
        }
        if has_bedrock_route && !uses_bedrock {
            let label = bedrock_sources
                .first()
                .map(environment_source_label)
                .unwrap_or_else(|| "AWS credentials unavailable".to_string());
            for line in gjc_tui::utils::wrap_text_with_ansi(
                &format!("  Bedrock route: {label}"),
                MAX_STATUS_VALUE_WIDTH,
            ) {
                lines.push(line);
            }
        }
        let shadowed: Vec<String> = match &active {
            Some(active) if active.layer != SourceLayer::Pending => sources
                .iter()
                .filter(|s| !(varies && s.layer == SourceLayer::Config))
                .filter(|s| s.label != active.label)
                .filter(|s| {
                    !(active.layer == SourceLayer::Stored
                        && s.layer == SourceLayer::Stored
                        && s.kind == active.kind)
                })
                .map(|s| s.label.clone())
                .collect(),
            _ => Vec::new(),
        };
        if !shadowed.is_empty() {
            let dedup: BTreeSet<String> = shadowed.into_iter().collect();
            for line in gjc_tui::utils::wrap_text_with_ansi(
                &format!(
                    "  shadowed: {}",
                    dedup.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
                MAX_STATUS_VALUE_WIDTH,
            ) {
                lines.push(line);
            }
        }
    }
    lines.join("\n")
}

/// 원본 `getEffectiveCredentialType`의 근사(고정·세션 포인터·저장 행·환경·대체 순서).
fn effective_credential_type(
    provider: &str,
    entries: &[gjc_session::sqlite_ro::StoredCredential],
    config_sources: &[ConfigSource],
    environment_sources: &[EnvSource],
    runtime_override: bool,
) -> Option<SourceKind> {
    let storage = storage_provider(provider);
    if runtime_override || !config_sources.is_empty() {
        return Some(SourceKind::ApiKey);
    }
    let pins = auth_store::pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(id) = pins.get(storage)
        && let Some(row) = entries.iter().find(|e| e.id == *id)
    {
        return Some(if row.kind == "oauth" {
            SourceKind::OAuth
        } else {
            SourceKind::ApiKey
        });
    }
    let session = auth_store::session_rows()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(id) = session.get(storage)
        && entries.iter().any(|e| e.id == *id && e.kind == "oauth")
    {
        return Some(SourceKind::OAuth);
    }
    if entries
        .iter()
        .any(|e| e.kind == "api_key" && stored_key_usability(e) != Some(false))
    {
        return Some(SourceKind::ApiKey);
    }
    if entries.iter().any(|e| e.kind == "oauth") {
        return Some(SourceKind::OAuth);
    }
    if entries.iter().any(|e| e.kind == "api_key") {
        return Some(SourceKind::ApiKey);
    }
    // 원본 `getEnvApiKey(provider) || #resolveFallback`: 호출자가 넘긴 환경 출처 목록에
    // 이미 vertex ADC·AWS 정적/프로파일 출처가 들어 있다.
    if !environment_sources.is_empty() {
        return Some(SourceKind::ApiKey);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_session::models::CredentialEnv;

    fn tmp_paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(dir.path().join("agent"));
        (dir, paths)
    }

    fn env_of(pairs: &[(&str, &str)]) -> CredentialEnv {
        CredentialEnv::from_map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn 인자_파서() {
        let p = parse_setup_args("--preset minimax --force");
        assert_eq!(p.preset.as_deref(), Some("minimax"));
        assert!(p.force);
        let p = parse_setup_args("minimax -f");
        assert_eq!(p.preset.as_deref(), Some("minimax"));
        assert!(p.force);
        let p = parse_setup_args(
            "--compat openai --provider foo --base-url https://x/v1 --api-key-env K --model m1 --models m2 --discover",
        );
        assert_eq!(p.compat.as_deref(), Some("openai"));
        assert_eq!(p.provider.as_deref(), Some("foo"));
        assert_eq!(p.base_url.as_deref(), Some("https://x/v1"));
        assert_eq!(p.api_key_env.as_deref(), Some("K"));
        assert_eq!(p.models, ["m1", "m2"]);
        assert!(p.discover);
        let p = parse_setup_args("--api-key SECRET --preset x");
        assert!(p.rejected_raw_api_key);
        // 알 수 없는 옵션은 값을 소비하지 않는다(원본): --bogus 뒤의 x가 프리셋이 된다.
        let p = parse_setup_args("--bogus x");
        assert_eq!(p.preset.as_deref(), Some("x"));
    }

    #[test]
    fn 프리셋_목록_원본과_같다() {
        let expected = "glm (aliases: zai, z-ai, bigmodel): OpenAI-compatible GLM endpoint from zAI/BigModel\n\
cline-pass (aliases: clinepass, cline): ClinePass subscription models discovered from Cline's upstream models.dev catalog\n\
commandcode-goat (aliases: commandcode, command-code, goat): Command Code GOAT coding-plan models discovered from its OpenAI-compatible Provider API\n\
alibaba-token-plan (aliases: alibaba, token-plan): OpenAI-compatible Alibaba Token Plan endpoint\n\
minimax (aliases: minimax-code): OpenAI-compatible MiniMax Coding Plan endpoint\n\
minimax-cn (aliases: minimax-code-cn, minimaxi): OpenAI-compatible MiniMax China endpoint\n\
cheaper-inference (aliases: cheaperinference): OpenAI-compatible Cheaper Inference LLM gateway with live model discovery\n\
cloudgpu (aliases: cloudgpu-app): OpenAI-compatible CloudGPU model API gateway with live model discovery\n\
ionet (aliases: io-net, io-intelligence): OpenAI-compatible IO Intelligence endpoint by io.net with live model discovery\n\
litellm (aliases: litellm-proxy): OpenAI-compatible LiteLLM proxy endpoint (user-supplied base URL) with live model discovery\n\
llmtr (aliases: llmtr-com): OpenAI-compatible LLMTR gateway with live model discovery\n\
openai-compatible-proxy (aliases: openai-proxy, compatible-proxy, custom-proxy): Generic OpenAI-compatible gateway (OpenRouter, OpenCode Go, custom) with live model discovery\n\
requesty (aliases: requesty-ai): OpenAI-compatible Requesty LLM gateway routing to first-party providers\n\
runcrate (aliases: runcrate-ai): OpenAI-compatible Runcrate inference endpoint with live model discovery\n\
standardcompute (aliases: standard-compute): OpenAI-compatible Standard Compute gateway that routes each request to the cheapest capable model, with live model discovery\n\
teamorouter (aliases: teamo-router): OpenAI-compatible TeamoRouter gateway for GLM, Kimi, DeepSeek, Qwen, Claude, GPT and Gemini, with live model discovery\n\
uberllm (aliases: uberllm-dev): OpenAI-compatible UberLLM gateway with live model discovery\n\
worldrouter: OpenAI-compatible WorldRouter gateway with live model discovery";
        assert_eq!(format_provider_preset_list(), expected);
    }

    #[test]
    fn 쓰임새_문구() {
        let text = provider_setup_usage();
        assert!(
            text.starts_with(
                "Provider onboarding\nPresets: /provider add --preset <id> [--force]\n"
            )
        );
        assert!(text.contains("Aliases include minimax, zai, alibaba, cline, command-code, goat, ionet, runcrate, cheaper-inference, standardcompute, uberllm, requesty, llmtr, worldrouter, and teamorouter."));
        assert!(text.contains("API providers: /provider add --compat <openai|anthropic> --provider <id> --base-url <url> --api-key-env <ENV> (--model <model> | --discover) [--force]"));
        assert!(text.contains("Credential status: /provider status"));
        assert!(text.contains(
            "OAuth/subscription providers: /provider login [provider-id] or /login [provider-id]"
        ));
        assert!(text.ends_with(
            "Headless OAuth callbacks can be pasted with /login <redirect URL or code>."
        ));
        assert_eq!(
            onboarding_guide(),
            "Provider preset setup:\n/provider add --preset <id>\nCustom API-compatible provider setup:\n/provider add --compat <openai|anthropic> --provider <id> --base-url <url> --api-key-env <ENV> (--model <model> | --discover)\ngjc setup provider"
        );
    }

    #[test]
    fn 상대_models_path와_비yaml_확장자_검증() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        // 비-.yml/.yaml 확장자는 쓰기 전에 거부된다.
        let bad = add_api_compatible_provider(
            &AddInput {
                preset: Some("worldrouter".into()),
                models_path: Some(paths.agent_dir().join("custom.json")),
                ..Default::default()
            },
            &paths,
            &env,
        )
        .unwrap_err();
        assert!(
            bad.starts_with("Models config path must end with .yml or .yaml:"),
            "{bad}"
        );

        // 상위 디렉터리 없는 순수 파일명 경로도 create_dir_all("") ENOENT 없이 절대화되어 저장된다.
        let rel_path = PathBuf::from(format!("custom-rel-{}.yml", std::process::id()));
        let abs = absolute_config_path(rel_path.clone());
        let _ = std::fs::remove_file(&abs);
        let res = add_api_compatible_provider(
            &AddInput {
                compatibility: Some("openai".into()),
                provider_id: Some("reltest".into()),
                base_url: Some("https://example.invalid/v1".into()),
                api_key_env: Some("RELTEST_KEY".into()),
                models: vec!["m1".into()],
                models_path: Some(rel_path),
                ..Default::default()
            },
            &paths,
            &env,
        );
        let _ = std::fs::remove_file(&abs);
        let ok = res.unwrap();
        assert_eq!(ok.models_path, abs);
    }

    #[test]
    fn 사용불가_핀은_env키를_가리고_리터럴키에는_양보한다() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("models.yml"),
            "providers:\n  pinenv:\n    baseUrl: https://x/v1\n    apiKeyEnv: PINENV_KEY\n    api: openai-responses\n    auth: apiKey\n    models:\n      - id: m1\n  pinlit:\n    baseUrl: https://y/v1\n    apiKey: literal-secret\n    api: openai-responses\n    auth: apiKey\n    models:\n      - id: m2\n",
        )
        .unwrap();
        let paths = Paths::with_agent_dir(&agent);
        let env = env_of(&[("PINENV_KEY", "from-env")]);
        gjc_session::auth_store::mark_pin_unavailable("pinenv", "email:gone@x.io");
        gjc_session::auth_store::mark_pin_unavailable("pinlit", "email:gone@x.io");
        let text = build_status_text(&paths, &env, None);
        gjc_session::auth_store::clear_unavailable_pin("pinenv");
        gjc_session::auth_store::clear_unavailable_pin("pinlit");
        assert!(
            text.contains("\npinenv: selected credential unavailable"),
            "{text}"
        );
        assert!(
            text.contains("\npinlit: API key (models.yml)"),
            "{text}"
        );
    }

    #[test]
    fn 프리셋_추가_및_쓰기() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        let input = AddInput {
            preset: Some("minimax".to_string()),
            force: true,
            ..Default::default()
        };
        let result = add_api_compatible_provider(&input, &paths, &env).unwrap();
        assert_eq!(result.provider_id, "minimax-code");
        assert_eq!(result.api, "openai-completions");
        assert_eq!(
            format_setup_result(&result),
            format!(
                "Provider 'minimax-code' configured as openai-compatible.\nPreset: MiniMax Coding Plan\nModels: MiniMax-M3\nBase URL: https://api.minimax.io/v1\nAPI key: *** (environment variable)\nConfig: {}",
                paths.models_yml().display()
            )
        );
        let text = std::fs::read_to_string(paths.models_yml()).unwrap();
        let expected = "providers: \n  minimax-code: \n    baseUrl: https://api.minimax.io/v1\n    apiKeyEnv: MINIMAX_CODE_API_KEY\n    api: openai-completions\n    compat: \n      supportsStore: false\n      supportsDeveloperRole: false\n      supportsReasoningEffort: false\n      reasoningContentField: reasoning_content\n    auth: apiKey\n    models: \n      - id: MiniMax-M3";
        assert_eq!(text, expected);
    }

    #[test]
    fn 프리셋_모델별_api_쓰기() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        let input = AddInput {
            preset: Some("alibaba".to_string()),
            ..Default::default()
        };
        let result = add_api_compatible_provider(&input, &paths, &env).unwrap();
        assert_eq!(
            result.model_ids,
            [
                "qwen3.8-max-preview",
                "qwen3.8-max",
                "glm-5.2",
                "deepseek-v4-pro"
            ]
        );
        let text = std::fs::read_to_string(paths.models_yml()).unwrap();
        assert!(text.contains("      - id: qwen3.8-max-preview\n        api: openai-responses\n      - id: qwen3.8-max\n        api: openai-responses"));
    }

    #[test]
    fn 사용자_공급자_추가() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        let input = AddInput {
            compatibility: Some("anthropic".to_string()),
            provider_id: Some("bar".to_string()),
            base_url: Some("http://127.0.0.1:8080/v1".to_string()),
            api_key_env: Some("BAR_KEY".to_string()),
            models: vec!["m3".to_string()],
            ..Default::default()
        };
        let result = add_api_compatible_provider(&input, &paths, &env).unwrap();
        assert_eq!(result.api, "anthropic-messages");
        let text = std::fs::read_to_string(paths.models_yml()).unwrap();
        assert_eq!(
            text,
            "providers: \n  bar: \n    baseUrl: http://127.0.0.1:8080/v1\n    apiKeyEnv: BAR_KEY\n    api: anthropic-messages\n    auth: apiKey\n    models: \n      - id: m3"
        );
    }

    #[test]
    fn 검증_오류_문구() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        let err = |input: AddInput| add_api_compatible_provider(&input, &paths, &env).unwrap_err();
        assert_eq!(
            err(AddInput::default()),
            "Provider compatibility is required unless --preset is used."
        );
        assert_eq!(
            err(AddInput {
                compatibility: Some("bogus".into()),
                ..Default::default()
            }),
            "Provider compatibility must be 'openai' or 'anthropic'."
        );
        assert_eq!(
            err(AddInput {
                compatibility: Some("openai".into()),
                provider_id: Some("bad/id".into()),
                base_url: Some("https://x/v1".into()),
                api_key_env: Some("K".into()),
                models: vec!["m".into()],
                ..Default::default()
            }),
            "Provider id must use lowercase letters, numbers, dots, underscores, or hyphens."
        );
        assert_eq!(
            err(AddInput {
                compatibility: Some("openai".into()),
                provider_id: Some("x".into()),
                base_url: Some("http://remote.test/v1".into()),
                api_key_env: Some("K".into()),
                models: vec!["m".into()],
                ..Default::default()
            }),
            "Base URL must use https unless it targets localhost or a loopback address."
        );
        assert_eq!(
            err(AddInput {
                preset: Some("litellm".into()),
                ..Default::default()
            }),
            "Provider preset 'litellm' requires --base-url <url> (your proxy endpoint). Use --compat openai for a fully custom provider instead."
        );
        assert_eq!(
            err(AddInput {
                preset: Some("minimax".into()),
                models: vec!["x".into()],
                ..Default::default()
            }),
            "Provider preset 'minimax' uses fixed model ids; omit --model or use --compat openai for a custom provider."
        );
        assert_eq!(
            err(AddInput {
                preset: Some("minimax".into()),
                api_key_env: Some("OTHER".into()),
                ..Default::default()
            }),
            "Provider preset 'minimax' uses MINIMAX_CODE_API_KEY; omit --api-key-env or use --compat openai for a custom provider."
        );
        assert!(err(AddInput { preset: Some("bogus".into()), ..Default::default() }).starts_with("Unknown provider preset 'bogus'. Available presets:\nglm (aliases: zai, z-ai, bigmodel)"));
        assert_eq!(
            err(AddInput {
                compatibility: Some("openai".into()),
                provider_id: Some("x".into()),
                base_url: Some("https://x/v1".into()),
                api_key_env: Some("1BAD".into()),
                models: vec!["m".into()],
                ..Default::default()
            }),
            "API key environment variable must be a valid environment variable name."
        );
        assert_eq!(
            err(AddInput {
                compatibility: Some("openai".into()),
                provider_id: Some("x".into()),
                base_url: Some("https://x/v1".into()),
                api_key_env: Some("K".into()),
                ..Default::default()
            }),
            "At least one model id or model discovery is required. Use --model <id> or --discover."
        );
    }

    #[test]
    fn 중복과_force() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        let mk = |provider: &str| AddInput {
            compatibility: Some("openai".into()),
            provider_id: Some(provider.into()),
            base_url: Some("https://x/v1".into()),
            api_key_env: Some("K".into()),
            models: vec!["m".into()],
            ..Default::default()
        };
        add_api_compatible_provider(&mk("Foo"), &paths, &env).unwrap();
        assert_eq!(
            add_api_compatible_provider(&mk("foo"), &paths, &env).unwrap_err(),
            "Provider 'foo' already exists. Use --force to replace it."
        );
        assert!(
            add_api_compatible_provider(
                &AddInput {
                    force: true,
                    ..mk("foo")
                },
                &paths,
                &env
            )
            .is_ok()
        );
    }

    #[test]
    fn 상태_텍스트_없음과_env() {
        let (_dir, paths) = tmp_paths();
        let env = env_of(&[]);
        assert_eq!(
            build_status_text(&paths, &env, None),
            "No configured provider credentials."
        );
        let env = env_of(&[("OPENAI_API_KEY", "sk-x")]);
        let text = build_status_text(&paths, &env, None);
        assert!(
            text.starts_with("Provider credentials (active source per provider):"),
            "{text}"
        );
        assert!(
            text.contains("\nopenai: API key (env OPENAI_API_KEY)"),
            "{text}"
        );
    }

    #[test]
    fn 상태_텍스트_models_yml과_저장자격() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("models.yml"), "providers:\n  foo:\n    baseUrl: https://x/v1\n    apiKeyEnv: FOO_KEY\n    api: openai-responses\n    auth: apiKey\n    models:\n      - id: m1\n").unwrap();
        let paths = Paths::with_agent_dir(&agent);
        let env = env_of(&[("FOO_KEY", "v")]);
        let text = build_status_text(&paths, &env, None);
        assert!(text.contains("\nfoo: API key (env FOO_KEY)"), "{text}");

        // env 출처 설정은 저장 api_key 행에 양보한다(원본 `hasLiteralConfigApiKey` 거짓 갈래).
        let db = gjc_session::auth_store::AuthDb::new(&paths.agent_db());
        db.ensure_schema().unwrap();
        db.upsert("foo", "api_key", r#"{"key":"stored-key"}"#, None)
            .unwrap();
        let text = build_status_text(&paths, &env, None);
        assert!(
            text.contains("\nfoo: API key (stored credential id:"),
            "{text}"
        );
        assert!(text.contains("shadowed: API key (env FOO_KEY)"), "{text}");

        // env가 없으면 저장 행이 활성 출처다.
        let env2 = env_of(&[]);
        let text = build_status_text(&paths, &env2, None);
        assert!(
            text.contains("\nfoo: API key (stored credential id:"),
            "{text}"
        );
    }

    #[test]
    fn 상태_텍스트_oauth_라벨() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        let paths = Paths::with_agent_dir(&agent);
        let db = gjc_session::auth_store::AuthDb::new(&paths.agent_db());
        db.ensure_schema().unwrap();
        db.upsert(
            "anthropic",
            "oauth",
            r#"{"access":"a","refresh":"r","expires":9e15,"email":"me@x.io"}"#,
            None,
        )
        .unwrap();
        let env = env_of(&[]);
        let text = build_status_text(&paths, &env, None);
        assert!(
            text.contains("\nanthropic: OAuth (account me@x.io)"),
            "{text}"
        );
    }

    #[test]
    fn yaml_방출_모양() {
        let mut root = Map::new();
        let mut providers = Map::new();
        let mut foo = Map::new();
        foo.insert("baseUrl".to_string(), json_str("https://x/v1"));
        foo.insert("api".to_string(), json_str("openai-responses"));
        providers.insert("foo".to_string(), Value::Object(foo));
        root.insert("providers".to_string(), Value::Object(providers));
        assert_eq!(
            emit_yaml(&root),
            "providers: \n  foo: \n    baseUrl: https://x/v1\n    api: openai-responses"
        );
    }

    fn json_str(s: &str) -> Value {
        Value::String(s.to_string())
    }
}

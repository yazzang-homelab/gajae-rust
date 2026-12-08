//! 원본 `PROVIDER_DESCRIPTORS`(`ai/src/provider-models/descriptors.ts`) 중 라우터·게이트웨이 계열 공급자의 동적 모델 조회기.
//! 대상: openrouter, kilo, vercel-ai-gateway, zenmux, opengateway, bizrouter, nanogpt, fireworks,
//! commandcode-goat, opencode-zen, opencode-go(원본 `ai/src/provider-models/openai-compat.ts`).
//! 계약: [`fetcher`]는 이 파일이 맡은 공급자가 아니면 `None`, 맡았지만 동적 조회가 없으면(예: 키 없음) `Some(None)`.

use crate::catalog;
use crate::model_json::{ModelObj, js_stringify, num};
use crate::model_manager::{
    Entry, FetchOpts, Http, ModelFetcher, ModelsDev, cost_obj, fetch_openai_compatible_models, map_with_bundled_reference, nf, obj,
    reference_map, st, to_model_name, to_number, to_positive, MODELS_LIST_TIMEOUT, UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS,
};
use crate::model_policy::bundled_models;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 이 파일이 맡은 공급자 id.
pub(crate) const PROVIDERS: &[&str] = &[
    "openrouter",
    "kilo",
    "vercel-ai-gateway",
    "zenmux",
    "opengateway",
    "bizrouter",
    "nanogpt",
    "fireworks",
    "commandcode-goat",
    "opencode-zen",
    "opencode-go",
];

pub(crate) fn fetcher<'a>(
    http: Arc<dyn Http>,
    models_dev: &'a ModelsDev,
    provider: &str,
    api_key: Option<String>,
    base_url: Option<String>,
) -> Option<Option<ModelFetcher<'a>>> {
    match provider {
        // openrouter·kilo·vercel-ai-gateway는 원본이 `fetchDynamicModels`를 키 없이도 둔다(인증 헤더만 안 붙는다).
        "openrouter" => Some(Some(openrouter_fetcher(http, api_key, base_url))),
        "kilo" => Some(Some(kilo_fetcher(http, api_key, base_url))),
        "vercel-ai-gateway" => Some(Some(vercel_ai_gateway_fetcher(http, api_key, base_url))),
        // 나머지는 원본 `...(apiKey && { fetchDynamicModels })`: 키가 없으면 `Some(None)`.
        "zenmux" => Some(api_key.filter(|k| !k.is_empty()).map(|key| zenmux_fetcher(http, key, base_url))),
        "opengateway" => Some(api_key.filter(|k| !k.is_empty()).map(|key| opengateway_fetcher(http, key, base_url))),
        "bizrouter" => Some(api_key.filter(|k| !k.is_empty()).map(|key| bizrouter_fetcher(http, key, base_url))),
        "nanogpt" => Some(api_key.filter(|k| !k.is_empty()).map(|key| nanogpt_fetcher(http, key, base_url))),
        "fireworks" => Some(api_key.filter(|k| !k.is_empty()).map(|key| fireworks_fetcher(http, models_dev, key, base_url))),
        "commandcode-goat" => Some(api_key.filter(|k| !k.is_empty()).map(|key| commandcode_fetcher(http, key, base_url))),
        "opencode-zen" => Some(api_key.filter(|k| !k.is_empty()).map(|key| opencode_fetcher(http, "opencode-zen", key, base_url))),
        "opencode-go" => Some(api_key.filter(|k| !k.is_empty()).map(|key| opencode_fetcher(http, "opencode-go", key, base_url))),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 공통 보조(원본 `utils.ts`·`openai-compat.ts`의 도우미)
// ---------------------------------------------------------------------------

/// 원본 `isRecord`.
fn rec(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

/// 원본 `toBoolean`: 불리언만 값으로 본다.
fn to_boolean(v: Option<&Value>) -> Option<bool> {
    v.and_then(Value::as_bool)
}

/// 원본 `toInputCapabilities`: 배열 안에 "image"가 있으면 text+image, 아니면 text만.
fn to_input_capabilities(v: Option<&Value>) -> Value {
    let image = v.and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| x.as_str() == Some("image")));
    if image {
        json!(["text", "image"])
    } else {
        json!(["text"])
    }
}

/// JS 진리값 판정(`!`·`||`의 피연산자).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => true,
    }
}

/// JS `String(v)`의 근사: 숫자는 JS 표기, 배열은 `,` 연결(그 안의 null/빈 칸은 빈 문자열), 객체는 `[object Object]`.
fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(_) => js_stringify(v),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// JS `parseFloat`: 앞 공백을 건너고 `±`, `Infinity`, `숫자[.숫자][e±숫자]`의 가장 긴 접두만 읽는다.
fn js_parse_float(s: &str) -> f64 {
    let t = s.trim_start();
    let (sign, rest) = match t.as_bytes().first() {
        Some(b'+') => (1.0, &t[1..]),
        Some(b'-') => (-1.0, &t[1..]),
        _ => (1.0, t),
    };
    if let Some(r) = rest.strip_prefix("Infinity") {
        let _ = r;
        return sign * f64::INFINITY;
    }
    let b = rest.as_bytes();
    let mut i = 0;
    let mut seen_digit = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        seen_digit = true;
    }
    if i < b.len() && b[i] == b'.' {
        let mut j = i + 1;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 || seen_digit {
            i = j;
            seen_digit = true;
        }
    }
    if !seen_digit {
        return f64::NAN;
    }
    let mut end = i;
    if end < b.len() && (b[end] == b'e' || b[end] == b'E') {
        let mut j = end + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let d0 = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > d0 {
            end = j;
        }
    }
    rest[..end].parse::<f64>().map(|v| v * sign).unwrap_or(f64::NAN)
}

/// 원본 `parseFloat(String(v))`: 숫자는 그대로, 나머지는 `String(v)`를 앞에서 읽는다.
fn parse_float_value(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        other => js_parse_float(&js_string(other)),
    }
}

/// 원본 `parseFloat(String(v ?? "0"))`: 값이 없거나 null이면 0.
fn parse_float_value_or_zero(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(v) => parse_float_value(v),
    }
}

/// 원본 `replace(/\/v1\/?$/u, "")`: 끝의 `/v1`이나 `/v1/`만 지운다.
fn strip_trailing_v1(s: &str) -> String {
    if let Some(x) = s.strip_suffix("/v1/") {
        x.to_string()
    } else if let Some(x) = s.strip_suffix("/v1") {
        x.to_string()
    } else {
        s.to_string()
    }
}

// ---------------------------------------------------------------------------
// 번들 참조(원본 `provider-models/bundled-references.ts`)
// ---------------------------------------------------------------------------

/// 원본 `createReferenceResolver`: 공급자 번들을 먼저 보고, 없으면 전체 번들에서 같은 id를 찾는다.
/// 전체 후보가 겹치면 contextWindow → maxTokens → provider === "openai" 순으로 큰 쪽이 이긴다.
fn reference_resolver(provider: &str) -> impl Fn(&str) -> Option<ModelObj> {
    let provider_refs = reference_map(provider);
    let mut global: HashMap<String, ModelObj> = HashMap::new();
    for p in catalog::bundled_providers() {
        for m in bundled_models(p) {
            let id = st(&m, "id").to_string();
            match global.get(&id) {
                None => {
                    global.insert(id, m);
                }
                Some(existing) => {
                    let (ctx, e_ctx) = (nf(&m, "contextWindow"), nf(existing, "contextWindow"));
                    let (max, e_max) = (nf(&m, "maxTokens"), nf(existing, "maxTokens"));
                    if ctx != e_ctx {
                        if ctx > e_ctx {
                            global.insert(id, m);
                        }
                    } else if max != e_max {
                        if max > e_max {
                            global.insert(id, m);
                        }
                    } else if st(existing, "provider") != "openai" && st(&m, "provider") == "openai" {
                        global.insert(id, m);
                    }
                }
            }
        }
    }
    move |id: &str| provider_refs.get(id).cloned().or_else(|| global.get(id).cloned())
}

// ---------------------------------------------------------------------------
// OpenCode Go 공식 모델(원본 `OPENCODE_GO_OFFICIAL_MODELS`, `openai-compat.ts:2747`)
// ---------------------------------------------------------------------------

/// 원본 `OpenCodeGoOfficialModelMetadata`(reasoning은 전부 true라 빼고 상수로 둔다).
struct GoMeta {
    name: &'static str,
    ctx: f64,
    max: f64,
    image: bool,
    /// (input, output, cacheRead, cacheWrite).
    cost: [f64; 4],
}

fn opencode_go_official(id: &str) -> Option<&'static GoMeta> {
    const T: &[(&str, GoMeta)] = &[
        ("union-alpha", GoMeta { name: "Union Alpha Free", ctx: 262_144.0, max: 131_072.0, image: true, cost: [0.0, 0.0, 0.0, 0.0] }),
        ("deepseek-v4-flash", GoMeta { name: "DeepSeek V4 Flash", ctx: 1_000_000.0, max: 384_000.0, image: false, cost: [0.14, 0.28, 0.0028, 0.0] }),
        ("deepseek-v4-pro", GoMeta { name: "DeepSeek V4 Pro", ctx: 1_000_000.0, max: 384_000.0, image: false, cost: [1.74, 3.48, 0.0145, 0.0] }),
        ("glm-5", GoMeta { name: "GLM-5", ctx: 204_800.0, max: 131_072.0, image: false, cost: [1.0, 3.2, 0.2, 0.0] }),
        ("glm-5.1", GoMeta { name: "GLM-5.1", ctx: 200_000.0, max: 131_072.0, image: false, cost: [1.4, 4.4, 0.26, 0.0] }),
        ("glm-5.2", GoMeta { name: "GLM-5.2", ctx: 1_000_000.0, max: 131_072.0, image: false, cost: [1.4, 4.4, 0.26, 0.0] }),
        ("kimi-k2.5", GoMeta { name: "Kimi K2.5", ctx: 262_144.0, max: 262_144.0, image: true, cost: [0.3, 1.9, 0.0, 0.0] }),
        ("kimi-k2.6", GoMeta { name: "Kimi K2.6", ctx: 262_144.0, max: 262_144.0, image: true, cost: [0.95, 4.0, 0.2, 0.0] }),
        ("kimi-k2.7-code", GoMeta { name: "Kimi K2.7 Code", ctx: 262_144.0, max: 262_144.0, image: true, cost: [0.95, 4.0, 0.19, 0.0] }),
        ("kimi-k3", GoMeta { name: "Kimi K3 (2x usage)", ctx: 1_048_576.0, max: 131_072.0, image: true, cost: [3.0, 15.0, 0.3, 0.0] }),
        ("minimax-m2.5", GoMeta { name: "MiniMax M2.5", ctx: 204_800.0, max: 131_072.0, image: false, cost: [0.3, 1.2, 0.06, 0.375] }),
        ("minimax-m2.7", GoMeta { name: "MiniMax M2.7", ctx: 204_800.0, max: 131_072.0, image: false, cost: [0.3, 1.2, 0.06, 0.375] }),
        ("minimax-m3", GoMeta { name: "MiniMax M3", ctx: 512_000.0, max: 128_000.0, image: true, cost: [0.3, 1.2, 0.06, 0.0] }),
        ("qwen3.5-plus", GoMeta { name: "Qwen3.5 Plus", ctx: 1_000_000.0, max: 65_536.0, image: true, cost: [0.4, 2.4, 0.0, 0.0] }),
        ("qwen3.6-plus", GoMeta { name: "Qwen3.6 Plus", ctx: 1_000_000.0, max: 65_536.0, image: true, cost: [2.0, 6.0, 0.2, 2.5] }),
        ("qwen3.7-max", GoMeta { name: "Qwen3.7 Max", ctx: 1_000_000.0, max: 65_536.0, image: false, cost: [2.5, 7.5, 0.5, 3.125] }),
        ("qwen3.7-plus", GoMeta { name: "Qwen3.7 Plus", ctx: 1_000_000.0, max: 64_000.0, image: true, cost: [1.2, 4.8, 0.12, 1.5] }),
        ("mimo-v2-omni", GoMeta { name: "MiMo-V2-Omni", ctx: 262_144.0, max: 131_072.0, image: true, cost: [0.4, 2.0, 0.08, 0.0] }),
        ("mimo-v2-pro", GoMeta { name: "MiMo-V2-Pro", ctx: 1_048_576.0, max: 131_072.0, image: false, cost: [1.0, 3.0, 0.2, 0.0] }),
        ("mimo-v2.5", GoMeta { name: "MiMo-V2.5", ctx: 1_048_576.0, max: 131_072.0, image: true, cost: [0.14, 0.28, 0.0028, 0.0] }),
        ("mimo-v2.5-pro", GoMeta { name: "MiMo-V2.5-Pro", ctx: 1_048_576.0, max: 131_072.0, image: false, cost: [1.74, 3.48, 0.0145, 0.0] }),
        ("hy3-preview", GoMeta { name: "Hy3 preview", ctx: 256_000.0, max: 64_000.0, image: false, cost: [0.066, 0.26, 0.029, 0.0] }),
        ("deepseek-v4-flash-vision-exp", GoMeta { name: "DeepSeek V4 Flash Vision Exp", ctx: 1_000_000.0, max: 384_000.0, image: true, cost: [0.22, 0.66, 0.007, 0.0] }),
        ("glm-5.3-flash", GoMeta { name: "GLM-5.3-Flash (2x usage)", ctx: 1_000_000.0, max: 131_072.0, image: true, cost: [0.075, 0.25, 0.015, 0.0] }),
        ("grok-4.6", GoMeta { name: "Grok 4.6", ctx: 500_000.0, max: 500_000.0, image: true, cost: [2.0, 6.0, 0.5, 0.0] }),
        ("hy4-preview", GoMeta { name: "Hy4 preview", ctx: 1_024_000.0, max: 64_000.0, image: false, cost: [0.834, 2.501, 0.042, 0.0] }),
        ("longcat-2.0", GoMeta { name: "LongCat-2.0", ctx: 1_000_000.0, max: 131_072.0, image: false, cost: [0.3, 1.2, 0.006, 0.0] }),
        ("muse-spark-1.2-contributor", GoMeta { name: "Muse Spark 1.2 Contributor", ctx: 1_048_576.0, max: 131_072.0, image: true, cost: [0.1, 0.2, 0.002, 0.0] }),
        ("muse-spark-1.3-contributor", GoMeta { name: "Muse Spark 1.3 Contributor", ctx: 1_048_576.0, max: 131_072.0, image: true, cost: [0.1, 0.2, 0.002, 0.0] }),
        ("qwen3.8-flash", GoMeta { name: "Qwen3.8 Flash", ctx: 1_000_000.0, max: 131_072.0, image: true, cost: [0.15, 0.47, 0.016, 0.2] }),
    ];
    T.iter().find(|(k, _)| *k == id).map(|(_, m)| m)
}

/// 원본 `applyOpenCodeGoOfficialMetadata`: 표에 있는 id면 이름·추론·입력·가격·한도를 표값으로 바꾼다.
fn apply_opencode_go_official_metadata(model: &mut ModelObj) {
    let Some(meta) = opencode_go_official(st(model, "id")) else { return };
    model.insert("name".into(), Value::from(meta.name));
    model.insert("reasoning".into(), Value::from(true));
    model.insert("input".into(), if meta.image { json!(["text", "image"]) } else { json!(["text"]) });
    model.insert("cost".into(), cost_obj(meta.cost[0], meta.cost[1], meta.cost[2], meta.cost[3]));
    model.insert("contextWindow".into(), num(meta.ctx));
    model.insert("maxTokens".into(), num(meta.max));
}

/// 원본 `createOpenCodeApiResolution`의 규칙 적용(`resolveApiByRules`):
/// id 재정의 → npm이 `@ai-sdk/openai`면 responses → `@ai-sdk/anthropic`이면 messages(bare base) →
/// `@ai-sdk/google`이면 generative-ai → 기본 completions. anthropic-messages만 `/v1` 없는 basePath를 쓴다.
fn opencode_resolve_api(_id: &str, raw: &ModelObj, base_path: &str, override_api: Option<&'static str>) -> (String, String) {
    let completions = format!("{base_path}/v1");
    let npm = raw.get("provider").and_then(|p| p.get("npm")).and_then(Value::as_str);
    let api: &str = override_api.unwrap_or(match npm {
        Some("@ai-sdk/openai") => "openai-responses",
        Some("@ai-sdk/anthropic") => "anthropic-messages",
        Some("@ai-sdk/google") => "google-generative-ai",
        _ => "openai-completions",
    });
    (api.to_string(), if api == "anthropic-messages" { base_path.to_string() } else { completions })
}

const OPENCODE_GO_BASE_PATH: &str = "https://opencode.ai/zen/go";

/// 원본 `OPENCODE_GO_API_OVERRIDES`: `/v1/chat/completions` 행과 `/v1/messages` 행, 그리고 responses 한 줄.
fn opencode_go_override(id: &str) -> Option<&'static str> {
    const CHAT: &[&str] = &[
        "deepseek-v4-flash",
        "deepseek-v4-flash-vision-exp",
        "deepseek-v4-pro",
        "glm-5.1",
        "glm-5.2",
        "glm-5.3-flash",
        "kimi-k2.6",
        "kimi-k2.7-code",
        "hy4-preview",
        "longcat-2.0",
        "mimo-v2.5",
        "mimo-v2.5-pro",
    ];
    const MSGS: &[&str] = &["minimax-m2.5", "minimax-m2.7", "minimax-m3", "qwen3.6-plus", "qwen3.7-max", "qwen3.7-plus", "qwen3.8-flash", "union-alpha"];
    if CHAT.contains(&id) {
        Some("openai-completions")
    } else if MSGS.contains(&id) {
        Some("anthropic-messages")
    } else if id == "muse-spark-1.3-contributor" {
        Some("openai-responses")
    } else {
        None
    }
}

/// 원본 `createOpenCodeGoOfficialModels`: 공식 표 전부를 해석한 api·주소로 만든다.
fn create_opencode_go_official_models() -> Vec<ModelObj> {
    const IDS: &[&str] = &[
        "union-alpha",
        "deepseek-v4-flash",
        "deepseek-v4-pro",
        "glm-5",
        "glm-5.1",
        "glm-5.2",
        "kimi-k2.5",
        "kimi-k2.6",
        "kimi-k2.7-code",
        "kimi-k3",
        "minimax-m2.5",
        "minimax-m2.7",
        "minimax-m3",
        "qwen3.5-plus",
        "qwen3.6-plus",
        "qwen3.7-max",
        "qwen3.7-plus",
        "mimo-v2-omni",
        "mimo-v2-pro",
        "mimo-v2.5",
        "mimo-v2.5-pro",
        "hy3-preview",
        "deepseek-v4-flash-vision-exp",
        "glm-5.3-flash",
        "grok-4.6",
        "hy4-preview",
        "longcat-2.0",
        "muse-spark-1.2-contributor",
        "muse-spark-1.3-contributor",
        "qwen3.8-flash",
    ];
    let empty = ModelObj::new();
    let mut out = Vec::new();
    for id in IDS {
        let Some(meta) = opencode_go_official(id) else {
            continue;
        };
        let (api, base) = opencode_resolve_api(id, &empty, OPENCODE_GO_BASE_PATH, opencode_go_override(id));
        out.push(obj(vec![
            ("id", Value::from(*id)),
            ("name", Value::from(meta.name)),
            ("api", Value::from(api)),
            ("provider", Value::from("opencode-go")),
            ("baseUrl", Value::from(base)),
            ("reasoning", Value::from(true)),
            ("input", if meta.image { json!(["text", "image"]) } else { json!(["text"]) }),
            ("cost", cost_obj(meta.cost[0], meta.cost[1], meta.cost[2], meta.cost[3])),
            ("contextWindow", num(meta.ctx)),
            ("maxTokens", num(meta.max)),
        ]));
    }
    out
}

// ---------------------------------------------------------------------------
// models.dev 설명자(원본 `MODELS_DEV_PROVIDER_DESCRIPTORS`·`mapModelsDevToModels`)
// fireworks의 `loadModelsDevReferences`가 전체 지도를 쓴다.
// ---------------------------------------------------------------------------

/// 원본 `ModelsDevProviderDescriptor` 중 이 구현이 쓰는 필드.
struct DevDesc {
    /// models.dev 본문의 공급자 키.
    key: &'static str,
    /// 우리 공급자 id.
    provider: &'static str,
    api: &'static str,
    base_url: &'static str,
    ctx: f64,
    max: f64,
    compat: Option<Value>,
    headers: Option<ModelObj>,
}

/// 원본 설명자 목록(`openai-compat.ts:2555`·`2592`·`2660`·`3032`, 같은 순서).
fn models_dev_descriptors() -> Vec<DevDesc> {
    let deepseek_compat = json!({
        "supportsDeveloperRole": false,
        "supportsReasoningEffort": true,
        "reasoningEffortMap": {"minimal": "high", "low": "high", "medium": "high", "high": "high", "xhigh": "max", "max": "max"},
        "maxTokensField": "max_tokens",
        "supportsToolChoice": false,
        "extraBody": {"thinking": {"type": "enabled"}},
        "reasoningContentField": "reasoning_content",
        "requiresReasoningContentForToolCalls": true,
        "requiresAssistantContentForToolCalls": true,
    });
    let xiaomi_compat = json!({"supportsStore": false, "thinkingFormat": "zai"});
    let minimax_code_compat =
        json!({"supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": false, "reasoningContentField": "reasoning_content"});
    let d = |key: &'static str, provider: &'static str, api: &'static str, base_url: &'static str, ctx: f64, max: f64| DevDesc {
        key,
        provider,
        api,
        base_url,
        ctx,
        max,
        compat: None,
        headers: None,
    };
    let mut v = vec![
        // --- Amazon Bedrock ---
        d("amazon-bedrock", "amazon-bedrock", "bedrock-converse-stream", "https://bedrock-runtime.us-east-1.amazonaws.com", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        // --- Core ---
        d("anthropic", "anthropic", "anthropic-messages", "https://api.anthropic.com", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("google", "google", "google-generative-ai", "https://generativelanguage.googleapis.com/v1beta", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("openai", "openai", "openai-responses", "", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("groq", "groq", "openai-completions", "https://api.groq.com/openai/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("cerebras", "cerebras", "openai-completions", "https://api.cerebras.ai/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("together", "together", "openai-completions", "https://api.together.xyz/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("nvidia", "nvidia", "openai-completions", "https://integrate.api.nvidia.com/v1", 131_072.0, UNK_MAX_TOKENS),
        d("xai", "xai", "openai-completions", "https://api.x.ai/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("deepinfra", "deepinfra", "openai-completions", "https://api.deepinfra.com/v1/openai", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        // --- Coding plans ---
        d("zai-coding-plan", "zai", "anthropic-messages", "https://api.z.ai/api/anthropic", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        // 원본은 `process.env.ZCODE_PLAN_ANTHROPIC_BASE_URL ?? "https://api.z.ai/api/anthropic"`(호출 시마다 읽는다).
        d("glm-zcode-coding-plan", "glm-zcode", "anthropic-messages", "https://api.z.ai/api/anthropic", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("minimax-coding-plan", "minimax-code", "openai-completions", "https://api.minimax.io/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("minimax-cn-coding-plan", "minimax-code-cn", "openai-completions", "https://api.minimaxi.com/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("alibaba-token-plan", "alibaba-token-plan", "openai-completions", "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        // --- Specialized ---
        d("cloudflare-ai-gateway", "cloudflare-ai-gateway", "anthropic-messages", "https://gateway.ai.cloudflare.com/v1/<account>/<gateway>/anthropic", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("mistral", "mistral", "openai-completions", "https://api.mistral.ai/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("opencode", "opencode-zen", "openai-completions", "https://opencode.ai/zen/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("opencode-go", "opencode-go", "openai-completions", "https://opencode.ai/zen/go/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("github-copilot", "github-copilot", "openai-completions", "https://api.githubcopilot.com", 128_000.0, 8192.0),
        d("minimax", "minimax", "anthropic-messages", "https://api.minimax.io/anthropic", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("minimax-cn", "minimax-cn", "anthropic-messages", "https://api.minimaxi.com/anthropic", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
        d("qwen-portal", "qwen-portal", "openai-completions", "https://portal.qwen.ai/v1", 128_000.0, 8192.0),
        d("zenmux", "zenmux", "openai-completions", "https://zenmux.ai/api/v1", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS),
    ];
    // deepseek은 xiaomi 계열 4개와 같은 공급자 키를 공유하지 않아 자리를 따로 둔다.
    let mut deepseek = d("deepseek", "deepseek", "openai-completions", "https://api.deepseek.com", UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS);
    deepseek.compat = Some(deepseek_compat);
    let mut xiaomi4 = vec![
        d("xiaomi", "xiaomi", "openai-completions", "https://api.xiaomimimo.com/v1", 262_144.0, 8192.0),
        d("xiaomi", "xiaomi-token-plan-sgp", "openai-completions", "https://token-plan-sgp.xiaomimimo.com/v1", 262_144.0, 8192.0),
        d("xiaomi", "xiaomi-token-plan-ams", "openai-completions", "https://token-plan-ams.xiaomimimo.com/v1", 262_144.0, 8192.0),
        d("xiaomi", "xiaomi-token-plan-cn", "openai-completions", "https://token-plan-cn.xiaomimimo.com/v1", 262_144.0, 8192.0),
    ];
    for x in &mut xiaomi4 {
        x.compat = Some(xiaomi_compat.clone());
    }
    v[12].compat = Some(minimax_code_compat.clone());
    v[13].compat = Some(minimax_code_compat);
    v[14].compat = Some(json!({"supportsDeveloperRole": false}));
    // 원본 순서는 xai → deepseek → deepinfra·xiaomi 4개는 deepinfra 뒤·minimax-coding-plan 앞이다.
    v.insert(9, deepseek);
    if let Some(pos) = v.iter().position(|x| x.key == "minimax-coding-plan") {
        for (i, x) in xiaomi4.into_iter().enumerate() {
            v.insert(pos + i, x);
        }
    } else {
        v.extend(xiaomi4);
    }
    if let Some(copilot) = v.iter_mut().find(|x| x.key == "github-copilot") {
        // 원본 `OPENCODE_HEADERS`(`utils/oauth/github-copilot.ts:12`).
        copilot.headers = Some(obj(vec![("User-Agent", Value::from("opencode/1.3.15"))]));
    }
    v
}

/// 원본 설명자 `filterModel`(없으면 `tool_call === true`만).
fn dev_filter(key: &str, id: &str, m: &ModelObj) -> bool {
    let tool = m.get("tool_call") == Some(&Value::Bool(true));
    match key {
        "amazon-bedrock" => {
            tool && !id.starts_with("ai21.jamba") && !id.starts_with("amazon.titan-text-express") && !id.starts_with("mistral.mistral-7b-instruct-v0")
        }
        "anthropic" => {
            tool && !(id.starts_with("claude-3-5-haiku")
                || id.starts_with("claude-3-7-sonnet")
                || id == "claude-3-opus-20240229"
                || id == "claude-3-sonnet-20240229")
        }
        "deepseek" => tool && id.starts_with("deepseek-v4"),
        // 원본 `filterActiveToolCallModels`.
        "opencode" | "opencode-go" | "github-copilot" | "zenmux" => tool && m.get("status").and_then(Value::as_str) != Some("deprecated"),
        _ => tool,
    }
}

/// 원본 `bedrockCrossRegionId`.
fn bedrock_cross_region_id(id: &str) -> String {
    const GLOBAL: &[&str] = &[
        "anthropic.claude-haiku-4-5",
        "anthropic.claude-sonnet-4",
        "anthropic.claude-opus-4-5",
        "amazon.nova-2-lite",
        "cohere.embed-v4",
        "twelvelabs.pegasus-1-2",
    ];
    const US: &[&str] = &[
        "amazon.nova-lite",
        "amazon.nova-micro",
        "amazon.nova-premier",
        "amazon.nova-pro",
        "anthropic.claude-3-7-sonnet",
        "anthropic.claude-opus-4-1",
        "anthropic.claude-opus-4-20250514",
        "deepseek.r1",
        "meta.llama3-2",
        "meta.llama3-3",
        "meta.llama4",
    ];
    if GLOBAL.iter().any(|p| id.starts_with(p)) {
        format!("global.{id}")
    } else if US.iter().any(|p| id.starts_with(p)) {
        format!("us.{id}")
    } else {
        id.to_string()
    }
}

/// 원본 `COPILOT_API_RESOLUTION_RULES`의 첫 규칙(`/^claude-(haiku|sonnet|opus)-(?:4|5)([.-]|$)/`).
fn copilot_is_claude_id(id: &str) -> bool {
    for fam in ["haiku", "sonnet", "opus"] {
        for g in ['4', '5'] {
            let p = format!("claude-{fam}-{g}");
            if let Some(rest) = id.strip_prefix(&p)
                && (rest.is_empty() || rest.starts_with('.') || rest.starts_with('-'))
            {
                return true;
            }
        }
    }
    false
}

/// 원본 설명자 `resolveApi`(없으면 설명자 기본 api·주소).
fn dev_resolve_api(desc: &DevDesc, id: &str, raw: &ModelObj, base_url: &str) -> (String, String) {
    match desc.key {
        "opencode" => opencode_resolve_api(id, raw, "https://opencode.ai/zen", (id == "union-alpha").then_some("anthropic-messages")),
        "opencode-go" => opencode_resolve_api(id, raw, OPENCODE_GO_BASE_PATH, opencode_go_override(id)),
        "github-copilot" => {
            if copilot_is_claude_id(id) {
                ("anthropic-messages".into(), desc.base_url.into())
            } else if id.starts_with("gpt-5") || id.starts_with("oswe") {
                ("openai-responses".into(), desc.base_url.into())
            } else {
                (desc.api.into(), desc.base_url.into())
            }
        }
        "zenmux" => {
            if id.starts_with("anthropic/") {
                ("anthropic-messages".into(), "https://zenmux.ai/api/anthropic".into())
            } else {
                ("openai-completions".into(), "https://zenmux.ai/api/v1".into())
            }
        }
        _ => (desc.api.into(), base_url.to_string()),
    }
}

/// 원본 설명자 `transformModel`(없으면 그대로 둔다).
fn dev_transform(key: &str, model: ModelObj, model_id: &str, raw: &ModelObj) -> Vec<ModelObj> {
    match key {
        "amazon-bedrock" => {
            // #7778: Profile-only models emit only us. and global. inference profiles, never bare id.
            if gjc_ai::model_family::is_bedrock_profile_only_model(model_id) {
                let mut us_model = model.clone();
                let us_id = format!("us.{model_id}");
                us_model.insert("id".into(), Value::from(us_id.as_str()));
                us_model.insert("name".into(), Value::from(to_model_name(raw.get("name"), &us_id)));
                let mut global_model = model;
                let global_id = format!("global.{model_id}");
                global_model.insert("id".into(), Value::from(global_id.as_str()));
                global_model.insert("name".into(), Value::from(to_model_name(raw.get("name"), &global_id)));
                return vec![us_model, global_model];
            }
            let cross = bedrock_cross_region_id(model_id);
            let mut bedrock = model;
            bedrock.insert("id".into(), Value::from(cross.as_str()));
            bedrock.insert("name".into(), Value::from(to_model_name(raw.get("name"), &cross)));
            // EU Geo 프로파일이 있는 Anthropic 계열만 EU 파생을 함께 낸다(Fable 5.1/5.2 제외).
            if gjc_ai::model_family::has_bedrock_eu_inference_profile(model_id) {
                let mut eu = bedrock.clone();
                eu.insert("id".into(), Value::from(format!("eu.{model_id}")));
                eu.insert("name".into(), Value::from(format!("{} (EU)", to_model_name(raw.get("name"), model_id))));
                vec![bedrock, eu]
            } else {
                vec![bedrock]
            }
        }
        "opencode-go" => {
            let mut m = model;
            apply_opencode_go_official_metadata(&mut m);
            vec![m]
        }
        "github-copilot" => {
            // compat은 openai-completions 모델에만 준다.
            let mut m = model;
            if st(&m, "api") == "openai-completions" {
                m.insert("compat".into(), json!({"supportsStore": false, "supportsDeveloperRole": false, "supportsReasoningEffort": false}));
            }
            vec![m]
        }
        _ => vec![model],
    }
}

/// 원본 `mapModelsDevToModels`(`openai-compat.ts:2315`).
fn map_models_dev_to_models(data: &Value) -> Vec<ModelObj> {
    let mut models = Vec::new();
    for desc in models_dev_descriptors() {
        let base_url = if desc.key == "glm-zcode-coding-plan" {
            std::env::var("ZCODE_PLAN_ANTHROPIC_BASE_URL").unwrap_or_else(|_| desc.base_url.to_string())
        } else {
            desc.base_url.to_string()
        };
        if let Some(models_value) = data.get(desc.key).and_then(|p| p.get("models")).and_then(Value::as_object) {
            for (model_id, raw_model) in models_value {
                let Some(raw) = raw_model.as_object() else { continue };
                if !dev_filter(desc.key, model_id, raw) {
                    continue;
                }
                let (api, resolved_base) = dev_resolve_api(&desc, model_id, raw, &base_url);
                let cost = rec(raw.get("cost")).cloned().unwrap_or_default();
                let limit = rec(raw.get("limit")).cloned().unwrap_or_default();
                let mut mapped = obj(vec![
                    ("id", Value::from(model_id.clone())),
                    ("name", Value::from(to_model_name(raw.get("name"), model_id))),
                    ("api", Value::from(api)),
                    ("provider", Value::from(desc.provider)),
                    ("baseUrl", Value::from(resolved_base)),
                    ("reasoning", Value::from(raw.get("reasoning") == Some(&Value::Bool(true)))),
                    ("input", to_input_capabilities(rec(raw.get("modalities")).and_then(|m| m.get("input")))),
                    (
                        "cost",
                        cost_obj(
                            cost.get("input").and_then(to_number).unwrap_or(0.0),
                            cost.get("output").and_then(to_number).unwrap_or(0.0),
                            cost.get("cache_read").and_then(to_number).unwrap_or(0.0),
                            cost.get("cache_write").and_then(to_number).unwrap_or(0.0),
                        ),
                    ),
                    ("contextWindow", num(to_positive(limit.get("context"), desc.ctx))),
                    ("maxTokens", num(to_positive(limit.get("output"), desc.max))),
                ]);
                if let Some(c) = &desc.compat {
                    mapped.insert("compat".into(), c.clone());
                }
                if let Some(h) = &desc.headers {
                    mapped.insert("headers".into(), Value::Object(h.clone()));
                }
                models.extend(dev_transform(desc.key, mapped, model_id, raw));
            }
        }
        // 원본 `appendModels`(공식 카탈로그가 models.dev에 없는 공급자용).
        if desc.key == "opencode-go" {
            models.extend(create_opencode_go_official_models());
        }
    }
    models
}

/// 원본 `createModelsDevReferenceMap`: 같은 id면 contextWindow, 같으면 maxTokens가 큰 쪽이 이긴다.
fn create_models_dev_reference_map(models: &[ModelObj]) -> HashMap<String, ModelObj> {
    let mut refs: HashMap<String, ModelObj> = HashMap::new();
    for m in models {
        let id = st(m, "id").to_string();
        match refs.get(&id) {
            None => {
                refs.insert(id, m.clone());
            }
            Some(existing) => {
                let (ctx, e_ctx) = (nf(m, "contextWindow"), nf(existing, "contextWindow"));
                if ctx > e_ctx || (ctx == e_ctx && nf(m, "maxTokens") > nf(existing, "maxTokens")) {
                    refs.insert(id, m.clone());
                }
            }
        }
    }
    refs
}

/// 원본 `loadModelsDevReferences`(`openai-compat.ts:753`): models.dev 전체 지도를 만들고, 실패하면 빈 지도.
fn load_models_dev_references(models_dev: &ModelsDev) -> HashMap<String, ModelObj> {
    match models_dev.fetch() {
        Ok(payload) => create_models_dev_reference_map(&map_models_dev_to_models(&payload)),
        Err(_) => HashMap::new(),
    }
}

// ---------------------------------------------------------------------------
// OpenRouter(원본 `openrouterModelManagerOptions`, `openai-compat.ts:1009`)
// ---------------------------------------------------------------------------

fn openrouter_fetcher<'a>(http: Arc<dyn Http>, api_key: Option<String>, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = base_url.unwrap_or_else(|| "https://openrouter.ai/api/v1".into());
    Box::new(move || {
        // `supported_parameters`가 배열이고 "tools"를 담을 때만 받는다.
        let filter = |entry: &Entry, _model: &ModelObj| {
            entry.get("supported_parameters").and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v.as_str() == Some("tools")))
        };
        let map = |entry: &Entry, mut model: ModelObj| -> Option<ModelObj> {
            let params: Vec<&str> = entry
                .get("supported_parameters")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let modality = match rec(entry.get("architecture")).and_then(|a| a.get("modality")) {
                None | Some(Value::Null) => String::new(),
                Some(v) => js_string(v),
            };
            let pricing = rec(entry.get("pricing"));
            // 토큰당 USD 문자열 → 백만 토큰당.
            let rate = |k: &str| parse_float_value_or_zero(pricing.and_then(|p| p.get(k))) * 1_000_000.0;
            let (c_in, c_out, c_r, c_w) = (rate("prompt"), rate("completion"), rate("input_cache_read"), rate("input_cache_write"));
            model.insert("reasoning".into(), Value::from(params.contains(&"reasoning")));
            model.insert("input".into(), if modality.contains("image") { json!(["text", "image"]) } else { json!(["text"]) });
            model.insert("cost".into(), cost_obj(c_in, c_out, c_r, c_w));
            if let Some(ctx) = entry.get("context_length").and_then(Value::as_f64) {
                model.insert("contextWindow".into(), num(ctx));
            }
            if let Some(max) = rec(entry.get("top_provider")).and_then(|t| t.get("max_completion_tokens")).and_then(Value::as_f64) {
                model.insert("maxTokens".into(), num(max));
            }
            if !params.contains(&"tool_choice") {
                model.insert("compat".into(), json!({"supportsToolChoice": false}));
            }
            // 장문 가격표: `pricing.overrides`에서 첫 양의 `min_prompt_tokens` 구간.
            if let Some(tier) = pricing.and_then(|p| p.get("overrides")).and_then(Value::as_array).and_then(|a| {
                a.iter().find(|o| rec(Some(o)).and_then(|t| t.get("min_prompt_tokens")).and_then(Value::as_f64).is_some_and(|n| n > 0.0))
            }) {
                let tier = rec(Some(tier)).cloned().unwrap_or_default();
                // 키가 없을 때만 폴백(명시된 null은 `String(null)` → NaN 그대로).
                let tr = |k: &str, fb: f64| match tier.get(k) {
                    None => fb,
                    Some(v) => parse_float_value(v) * 1_000_000.0,
                };
                model.insert(
                    "longContextPricing".into(),
                    Value::Object(obj(vec![
                        ("threshold", num(tier.get("min_prompt_tokens").and_then(Value::as_f64).unwrap_or(0.0))),
                        ("cost", cost_obj(tr("prompt", c_in), tr("completion", c_out), tr("input_cache_read", c_r), tr("input_cache_write", c_w))),
                    ])),
                );
            }
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "openrouter",
                base_url: &base,
                api_key: api_key.as_deref(),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: Some(&filter),
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// Kilo Gateway(원본 `kiloModelManagerOptions`, `openai-compat.ts:1330`)
// ---------------------------------------------------------------------------

fn kilo_fetcher<'a>(http: Arc<dyn Http>, api_key: Option<String>, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = base_url.unwrap_or_else(|| "https://api.kilo.ai/api/gateway".into());
    Box::new(move || {
        let map = |entry: &Entry, mut model: ModelObj| -> Option<ModelObj> {
            // OpenRouter 카탈로그 형태: 중첩 limits/modalities와 토큰당 USD 문자열 가격.
            let top_provider = rec(entry.get("top_provider"));
            let architecture = rec(entry.get("architecture"));
            let pricing = rec(entry.get("pricing"));
            let params: Vec<&str> = entry
                .get("supported_parameters")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let per_million = |v: Option<&Value>| match v.and_then(to_number) {
                Some(n) if n >= 0.0 => n * 1_000_000.0,
                _ => 0.0,
            };
            model.insert("reasoning".into(), Value::from(params.contains(&"reasoning")));
            model.insert("input".into(), to_input_capabilities(architecture.and_then(|a| a.get("input_modalities"))));
            model.insert(
                "cost".into(),
                cost_obj(
                    per_million(pricing.and_then(|p| p.get("prompt"))),
                    per_million(pricing.and_then(|p| p.get("completion"))),
                    per_million(pricing.and_then(|p| p.get("input_cache_read"))),
                    per_million(pricing.and_then(|p| p.get("input_cache_write"))),
                ),
            );
            let ctx = to_positive(entry.get("context_length"), nf(&model, "contextWindow"));
            model.insert("contextWindow".into(), num(ctx));
            let max = to_positive(top_provider.and_then(|t| t.get("max_completion_tokens")), nf(&model, "maxTokens"));
            model.insert("maxTokens".into(), num(max));
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "kilo",
                base_url: &base,
                api_key: api_key.as_deref(),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// Vercel AI Gateway(원본 `vercelAiGatewayModelManagerOptions`·`normalizeVercelAiGatewayBaseUrls`,
// `openai-compat.ts:1410`): 조회는 `/v1` 붙은 주소, 모델의 `baseUrl`은 뗀 주소.
// ---------------------------------------------------------------------------

fn normalize_vercel_ai_gateway_base_urls(raw: Option<&str>) -> (String, String) {
    let mut base = raw.map_or_else(|| "https://ai-gateway.vercel.sh".to_string(), |s| s.trim().to_string());
    while base.ends_with('/') {
        base.pop();
    }
    let catalog = if base.is_empty() || base.ends_with("/v1") { base.clone() } else { format!("{base}/v1") };
    (base.strip_suffix("/v1").map(str::to_string).unwrap_or(base), catalog)
}

fn vercel_ai_gateway_fetcher<'a>(http: Arc<dyn Http>, api_key: Option<String>, base_url: Option<String>) -> ModelFetcher<'a> {
    let (base, catalog) = normalize_vercel_ai_gateway_base_urls(base_url.as_deref());
    Box::new(move || {
        // `tags`에 "tool-use"가 있을 때만 받는다.
        let filter = |entry: &Entry, _model: &ModelObj| {
            entry.get("tags").and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v.as_str() == Some("tool-use")))
        };
        let base_m = base.clone();
        let map = move |entry: &Entry, mut model: ModelObj| -> Option<ModelObj> {
            let tags: Vec<&str> = entry.get("tags").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let pricing = rec(entry.get("pricing"));
            // 토큰당 USD(숫자·문자열) → 백만 토큰당.
            let rate = |k: &str| pricing.and_then(|p| p.get(k)).and_then(to_number).unwrap_or(0.0) * 1_000_000.0;
            model.insert("baseUrl".into(), Value::from(base_m.as_str()));
            model.insert("reasoning".into(), Value::from(tags.contains(&"reasoning")));
            model.insert("input".into(), if tags.contains(&"vision") { json!(["text", "image"]) } else { json!(["text"]) });
            model.insert("cost".into(), cost_obj(rate("input"), rate("output"), rate("input_cache_read"), rate("input_cache_write")));
            if let Some(ctx) = entry.get("context_window").and_then(Value::as_f64) {
                model.insert("contextWindow".into(), num(ctx));
            }
            if let Some(max) = entry.get("max_tokens").and_then(Value::as_f64) {
                model.insert("maxTokens".into(), num(max));
            }
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "anthropic-messages",
                provider: "vercel-ai-gateway",
                base_url: &catalog,
                api_key: api_key.as_deref(),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: Some(&filter),
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// ZenMux(원본 `zenmuxModelManagerOptions`·주소·가격 도우미, `openai-compat.ts:1085`·`1154`)
// ---------------------------------------------------------------------------

const ZENMUX_OPENAI_BASE_URL: &str = "https://zenmux.ai/api/v1";
const ZENMUX_ANTHROPIC_BASE_URL: &str = "https://zenmux.ai/api/anthropic";

/// 원본 `normalizeZenMuxOpenAiBaseUrl`: 공백·빈 값은 기본, 끝 `/` 한 개만 지운다.
fn normalize_zenmux_openai_base_url(raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => ZENMUX_OPENAI_BASE_URL.to_string(),
        Some(s) => s.strip_suffix('/').unwrap_or(s).to_string(),
    }
}

/// 원본 `toZenMuxAnthropicBaseUrl`: 경로 끝이 `/api/v1`이면 그 자리에 `/api/anthropic`, 아니면 `/api/anthropic`.
fn to_zenmux_anthropic_base_url(openai_base: &str) -> String {
    let Ok(u) = reqwest::Url::parse(openai_base) else {
        return ZENMUX_ANTHROPIC_BASE_URL.to_string();
    };
    let trimmed = u.path().trim_end_matches('/');
    let path = if let Some(head) = trimmed.strip_suffix("/api/v1") { format!("{head}/api/anthropic") } else { "/api/anthropic".to_string() };
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{}://{}{}{}", u.scheme(), u.host_str().unwrap_or_default(), port, path)
}

/// 원본 `isZenMuxAnthropicModel`: `owned_by`가 anthropic(대소문자 무시)이거나 id가 `anthropic/`로 시작.
fn is_zenmux_anthropic_model(entry: &Entry, id: &str) -> bool {
    if entry.get("owned_by").and_then(Value::as_str).is_some_and(|s| s.to_lowercase() == "anthropic") {
        return true;
    }
    id.to_lowercase().starts_with("anthropic/")
}

/// 원본 `getZenMuxPricingValue`: `pricings[key]` 배열에서 처음 숫자로 읽히는 `value`(없으면 0).
fn get_zenmux_pricing_value(pricings: Option<&Map<String, Value>>, key: &str) -> f64 {
    let Some(bucket) = pricings.and_then(|p| p.get(key)).and_then(Value::as_array) else {
        return 0.0;
    };
    for item in bucket {
        if let Some(v) = rec(Some(item)).and_then(|o| o.get("value")).and_then(to_number) {
            return v;
        }
    }
    0.0
}

/// 원본 `getZenMuxCacheWritePrice`: 1시간 → 5분 → 기본 순.
fn get_zenmux_cache_write_price(pricings: Option<&Map<String, Value>>) -> f64 {
    let one_hour = get_zenmux_pricing_value(pricings, "input_cache_write_1_h");
    if one_hour > 0.0 {
        return one_hour;
    }
    let five_min = get_zenmux_pricing_value(pricings, "input_cache_write_5_min");
    if five_min > 0.0 {
        return five_min;
    }
    get_zenmux_pricing_value(pricings, "input_cache_write")
}

fn zenmux_fetcher<'a>(http: Arc<dyn Http>, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let openai_base = normalize_zenmux_openai_base_url(base_url.as_deref());
    let anthropic_base = to_zenmux_anthropic_base_url(&openai_base);
    Box::new(move || {
        let (openai_b, anthropic_b) = (openai_base.clone(), anthropic_base.clone());
        let map = move |entry: &Entry, mut model: ModelObj| -> Option<ModelObj> {
            let pricings = rec(entry.get("pricings"));
            let capabilities = rec(entry.get("capabilities"));
            let is_anthropic = is_zenmux_anthropic_model(entry, st(&model, "id"));
            model.insert("name".into(), Value::from(to_model_name(entry.get("display_name"), st(&model, "name"))));
            model.insert("api".into(), Value::from(if is_anthropic { "anthropic-messages" } else { "openai-completions" }));
            model.insert("baseUrl".into(), Value::from(if is_anthropic { anthropic_b.as_str() } else { openai_b.as_str() }));
            let reasoning = capabilities.and_then(|c| c.get("reasoning")) == Some(&Value::Bool(true)) || truthy(model.get("reasoning"));
            model.insert("reasoning".into(), Value::from(reasoning));
            model.insert("input".into(), to_input_capabilities(entry.get("input_modalities")));
            model.insert(
                "cost".into(),
                cost_obj(
                    get_zenmux_pricing_value(pricings, "prompt"),
                    get_zenmux_pricing_value(pricings, "completion"),
                    get_zenmux_pricing_value(pricings, "input_cache_read"),
                    get_zenmux_cache_write_price(pricings),
                ),
            );
            let ctx = to_positive(entry.get("context_length"), nf(&model, "contextWindow"));
            model.insert("contextWindow".into(), num(ctx));
            let max = to_positive(entry.get("max_completion_tokens"), nf(&model, "maxTokens"));
            model.insert("maxTokens".into(), num(max));
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "zenmux",
                base_url: &openai_base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// OpenGateway(원본 `opengatewayModelManagerOptions`, `openai-compat.ts:1214`)
// ---------------------------------------------------------------------------

fn opengateway_fetcher<'a>(http: Arc<dyn Http>, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = base_url.unwrap_or_else(|| "https://apis.opengateway.ai/v1".into());
    let resolve = reference_resolver("opengateway");
    Box::new(move || {
        // `-ultrafast` 배포는 원류 모델의 기준을 빌린다.
        let resolve = &resolve;
        let base_m = base.clone();
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let id = st(&defaults, "id").to_string();
            let reference = resolve(&id).or_else(|| id.strip_suffix("-ultrafast").and_then(resolve));
            let mut mapped = map_with_bundled_reference(entry, defaults, reference.as_ref());
            let ctx = to_positive(entry.get("context_window"), nf(&mapped, "contextWindow"));
            mapped.insert("contextWindow".into(), num(ctx));
            let max = to_positive(entry.get("max_output_tokens"), nf(&mapped, "maxTokens"));
            mapped.insert("maxTokens".into(), num(max));
            mapped.insert("api".into(), Value::from("openai-completions"));
            mapped.insert("provider".into(), Value::from("opengateway"));
            mapped.insert("baseUrl".into(), Value::from(base_m.as_str()));
            Some(mapped)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "opengateway",
                base_url: &base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// BizRouter(원본 `bizrouterModelManagerOptions`·`toBizRouterPrice`, `openai-compat.ts:1254`)
// ---------------------------------------------------------------------------

/// 원본 `toBizRouterPrice`: 숫자로 읽히고 음수가 아니면 그 값, 아니면 폴백.
fn to_bizrouter_price(v: Option<&Value>, fallback: f64) -> f64 {
    match v.and_then(to_number) {
        Some(n) if n >= 0.0 => n,
        _ => fallback,
    }
}

fn bizrouter_fetcher<'a>(http: Arc<dyn Http>, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = base_url.unwrap_or_else(|| "https://api.bizrouter.ai/v1".into());
    let references = reference_map("bizrouter");
    Box::new(move || {
        let references = &references;
        let base_m = base.clone();
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let id = st(&defaults, "id").to_string();
            let mut mapped = map_with_bundled_reference(entry, defaults, references.get(&id));
            let m_cost = rec(mapped.get("cost")).cloned().unwrap_or_default();
            let (c_in, c_out) = (m_cost.get("input").and_then(Value::as_f64).unwrap_or(0.0), m_cost.get("output").and_then(Value::as_f64).unwrap_or(0.0));
            mapped.insert("name".into(), Value::from(to_model_name(entry.get("display_name"), st(&mapped, "name"))));
            let ctx = to_positive(entry.get("context_length"), nf(&mapped, "contextWindow"));
            mapped.insert("contextWindow".into(), num(ctx));
            let max = to_positive(entry.get("max_output_tokens"), nf(&mapped, "maxTokens"));
            mapped.insert("maxTokens".into(), num(max));
            mapped.insert("input".into(), to_input_capabilities(entry.get("input_modalities")));
            mapped.insert(
                "cost".into(),
                Value::Object(obj(vec![
                    ("input", num(to_bizrouter_price(entry.get("input_price_per_1m_usd"), c_in))),
                    ("output", num(to_bizrouter_price(entry.get("output_price_per_1m_usd"), c_out))),
                    // 캐시 가격은 변환된 모델 값을 그대로 가져온다.
                    ("cacheRead", m_cost.get("cacheRead").cloned().unwrap_or(Value::Null)),
                    ("cacheWrite", m_cost.get("cacheWrite").cloned().unwrap_or(Value::Null)),
                ])),
            );
            mapped.insert("api".into(), Value::from("openai-completions"));
            mapped.insert("provider".into(), Value::from("bizrouter"));
            mapped.insert("baseUrl".into(), Value::from(base_m.as_str()));
            Some(mapped)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "bizrouter",
                base_url: &base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// NanoGPT(원본 `nanoGptModelManagerOptions`, `openai-compat.ts:2017`)
// ---------------------------------------------------------------------------

/// 원본 `NANO_GPT_NON_TEXT_MODEL_TOKENS`.
const NANO_GPT_NON_TEXT_TOKENS: &[&str] = &["embedding", "image", "vision", "audio", "speech", "transcribe", "moderation", "realtime", "whisper", "tts"];

/// 원본 `NANO_GPT_THINKING_SUFFIX_RE`(`/:thinking(:[^:]+)?$/`)의 첫 일치 시작 위치.
fn nano_gpt_thinking_suffix_index(id: &str) -> Option<usize> {
    const PAT: &str = ":thinking";
    let mut start = 0;
    while let Some(off) = id[start..].find(PAT) {
        let i = start + off;
        let rest = &id[i + PAT.len()..];
        if rest.is_empty() || (rest.starts_with(':') && rest.len() > 1 && !rest[1..].contains(':')) {
            return Some(i);
        }
        start = i + 1;
    }
    None
}

/// 원본 `isLikelyNanoGptTextModelId`.
fn is_likely_nano_gpt_text_model_id(id: &str) -> bool {
    let normalized = id.trim().to_lowercase();
    if normalized.is_empty() {
        return false;
    }
    if nano_gpt_thinking_suffix_index(&normalized).is_some() {
        return false;
    }
    !NANO_GPT_NON_TEXT_TOKENS.iter().any(|t| normalized.contains(t))
}

fn nanogpt_fetcher<'a>(http: Arc<dyn Http>, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = base_url.unwrap_or_else(|| "https://nano-gpt.com/api/v1".into());
    let resolve = reference_resolver("nanogpt");
    Box::new(move || {
        // `:thinking` 파생이 있던 원본 id를 모아 목록이 끝난 뒤 원본을 추론 가능으로 단다.
        let thinking_bases = RefCell::new(HashSet::<String>::new());
        let resolve = &resolve;
        let bases = &thinking_bases;
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let id = st(&defaults, "id").to_string();
            let mut mapped = map_with_bundled_reference(entry, defaults, resolve(&id).as_ref());
            mapped.insert("api".into(), Value::from("openai-completions"));
            mapped.insert("provider".into(), Value::from("nanogpt"));
            Some(mapped)
        };
        let filter = move |_entry: &Entry, model: &ModelObj| -> bool {
            let id = st(model, "id");
            if let Some(i) = nano_gpt_thinking_suffix_index(id) {
                bases.borrow_mut().insert(id[..i].to_string());
                return false;
            }
            is_likely_nano_gpt_text_model_id(id)
        };
        let mut models = fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "nanogpt",
                base_url: &base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: Some(&filter),
                timeout: MODELS_LIST_TIMEOUT,
            },
        )?;
        let bases = thinking_bases.borrow();
        for m in models.iter_mut() {
            if !truthy(m.get("reasoning")) && bases.contains(st(m, "id")) {
                m.insert("reasoning".into(), Value::from(true));
            }
        }
        Some(models)
    })
}

// ---------------------------------------------------------------------------
// Fireworks(원본 `fireworksModelManagerOptions`·`toFireworksModelName`, `openai-compat.ts:763`·`720`;
// `toFireworksPublicModelId`는 `utils/fireworks-model-id.ts`)
// ---------------------------------------------------------------------------

/// 원본 `toFireworksPublicModelId`: `accounts/fireworks/models/` 접두를 떼고 숫자 사이의 `p`를 `.`로.
fn to_fireworks_public_model_id(id: &str) -> String {
    let stripped = id.strip_prefix("accounts/fireworks/models/").unwrap_or(id);
    let b = stripped.as_bytes();
    let mut out = String::with_capacity(stripped.len());
    for (i, c) in stripped.char_indices() {
        if c == 'p' && i > 0 && b[i - 1].is_ascii_digit() && i + 1 < stripped.len() && b[i + 1].is_ascii_digit() {
            out.push('.');
        } else {
            out.push(c);
        }
    }
    out
}

/// 원본 `toFireworksModelName`.
fn to_fireworks_model_name(entry: &Entry, fallback: &str) -> String {
    let name = to_model_name(entry.get("name"), "");
    if !name.is_empty() {
        return name;
    }
    let id = entry.get("id").and_then(Value::as_str).unwrap_or(fallback);
    let short = id.rsplit('/').next().unwrap_or(fallback);
    if fallback != id && fallback != short {
        return fallback.to_string();
    }
    short
        .split('-')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut it = p.chars();
            match it.next() {
                Some(c) => c.to_uppercase().collect::<String>() + it.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fireworks_fetcher<'a>(http: Arc<dyn Http>, models_dev: &'a ModelsDev, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let base = base_url.unwrap_or_else(|| "https://api.fireworks.ai/inference/v1".into());
    let bundled = reference_resolver("fireworks");
    Box::new(move || {
        let models_dev_refs = load_models_dev_references(models_dev);
        let bundled = &bundled;
        let base_m = base.clone();
        // 원본 `filterModel`: `supports_chat`·`supports_tools`가 불리언 true 둘 다여야 한다.
        let filter = |entry: &Entry, _model: &ModelObj| {
            to_boolean(entry.get("supports_chat")) == Some(true) && to_boolean(entry.get("supports_tools")) == Some(true)
        };
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let public_id = to_fireworks_public_model_id(st(&defaults, "id"));
            // `modelsDevReferences.get(id) ?? bundledReferences(id)`.
            let owned;
            let reference = match models_dev_refs.get(&public_id) {
                Some(r) => Some(r),
                None => {
                    owned = bundled(&public_id);
                    owned.as_ref()
                }
            };
            let mut model = map_with_bundled_reference(entry, defaults, reference);
            model.insert("id".into(), Value::from(public_id.as_str()));
            model.insert("api".into(), Value::from("openai-completions"));
            model.insert("provider".into(), Value::from("fireworks"));
            model.insert("baseUrl".into(), Value::from(base_m.as_str()));
            model.insert("name".into(), Value::from(to_fireworks_model_name(entry, st(&model, "name"))));
            model.insert("input".into(), if to_boolean(entry.get("supports_image_input")) == Some(true) { json!(["text", "image"]) } else { json!(["text"]) });
            let ctx = to_positive(entry.get("context_length"), nf(&model, "contextWindow"));
            model.insert("contextWindow".into(), num(ctx));
            let max = to_positive(entry.get("max_completion_tokens"), nf(&model, "maxTokens"));
            model.insert("maxTokens".into(), num(max));
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "fireworks",
                base_url: &base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: Some(&filter),
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// CommandCode Goat(원본 `commandCodeModelManagerOptions`, `openai-compat.ts:899`)
// ---------------------------------------------------------------------------

/// 원본 `/(?:^|\/)claude(?:[\w.-]|$)/iu`: 시작이나 `/` 뒤의 `claude` 다음에 단어 문자·`.`·`-`가 오거나 끝.
fn is_commandcode_claude(id: &str) -> bool {
    let lower = id.to_lowercase();
    let mut start = 0;
    while let Some(off) = lower[start..].find("claude") {
        let i = start + off;
        let prev_ok = i == 0 || lower.as_bytes()[i - 1] == b'/';
        if prev_ok {
            let rest = &lower[i + 6..];
            let next_ok =
                rest.is_empty() || rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-');
            if next_ok {
                return true;
            }
        }
        start = i + 1;
    }
    false
}

fn commandcode_fetcher<'a>(http: Arc<dyn Http>, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let openai_base = base_url.unwrap_or_else(|| "https://api.commandcode.ai/provider/v1".into());
    let anthropic_base = strip_trailing_v1(&openai_base);
    Box::new(move || {
        let anthropic_b = anthropic_base.clone();
        let map = move |_entry: &Entry, mut model: ModelObj| -> Option<ModelObj> {
            if is_commandcode_claude(st(&model, "id")) {
                model.insert("api".into(), Value::from("anthropic-messages"));
                model.insert("baseUrl".into(), Value::from(anthropic_b.as_str()));
            } else {
                model.insert("api".into(), Value::from("openai-completions"));
                let mut compat = rec(model.get("compat")).cloned().unwrap_or_default();
                compat.insert("supportsStore".into(), Value::from(false));
                compat.insert("supportsDeveloperRole".into(), Value::from(false));
                compat.insert("supportsReasoningEffort".into(), Value::from(false));
                compat.insert("maxTokensField".into(), Value::from("max_tokens"));
                compat.insert("reasoningContentField".into(), Value::from("reasoning_content"));
                model.insert("compat".into(), Value::Object(compat));
            }
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider: "commandcode-goat",
                base_url: &openai_base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// OpenCode(원본 `openCodeModelManagerOptions`, `openai-compat.ts:860`)
// ---------------------------------------------------------------------------

fn opencode_fetcher<'a>(http: Arc<dyn Http>, provider: &'static str, api_key: String, base_url: Option<String>) -> ModelFetcher<'a> {
    let default = if provider == "opencode-go" { "https://opencode.ai/zen/go/v1" } else { "https://opencode.ai/zen/v1" };
    let base = base_url.unwrap_or_else(|| default.to_string());
    let references = reference_map(provider);
    Box::new(move || {
        let references = &references;
        let map = move |entry: &Entry, defaults: ModelObj| -> Option<ModelObj> {
            let id = st(&defaults, "id").to_string();
            let mut model = map_with_bundled_reference(entry, defaults, references.get(&id));
            // 디스커버리는 `/v1/models`를 쓰지만 Anthropic 클라이언트는 `/v1/messages`를 스스로 붙이므로 끝의 `/v1`을 뗀다.
            if st(&model, "api") == "anthropic-messages" {
                let stripped = strip_trailing_v1(st(&model, "baseUrl"));
                model.insert("baseUrl".into(), Value::from(stripped));
            }
            if provider == "opencode-go" {
                apply_opencode_go_official_metadata(&mut model);
            }
            Some(model)
        };
        fetch_openai_compatible_models(
            http.as_ref(),
            &FetchOpts {
                api: "openai-completions",
                provider,
                base_url: &base,
                api_key: Some(&api_key),
                headers: Vec::new(),
                map_model: Some(&map),
                filter_model: None,
                timeout: MODELS_LIST_TIMEOUT,
            },
        )
    })
}

// ---------------------------------------------------------------------------
// 시험
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_manager::HttpResponse;
    use serde_json::json;
    use std::sync::Mutex;
    use std::time::Duration;

    /// 요청을 기록하고 경로별로 답하는 가짜 HTTP.
    /// 본 요청(주소, 헤더)과 경로별 응답.
    type Seen = Mutex<Vec<(String, Vec<(String, String)>)>>;
    type Reply = Box<dyn Fn(&str) -> (u16, String) + Send + Sync>;

    struct FakeHttp {
        seen: Seen,
        reply: Reply,
    }

    impl Http for FakeHttp {
        fn get(&self, url: &str, headers: &[(String, String)], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            self.seen.lock().unwrap().push((url.to_string(), headers.to_vec()));
            let (status, body) = (self.reply)(url);
            Ok(HttpResponse::new(status, body.into_bytes()))
        }
    }

    fn fake(body: &str) -> Arc<FakeHttp> {
        let body = body.to_string();
        Arc::new(FakeHttp { seen: Mutex::new(Vec::new()), reply: Box::new(move |_| (200, body.clone())) })
    }

    fn mk_dev(http: Arc<FakeHttp>) -> ModelsDev {
        ModelsDev::new(http, "http://dev.local/api.json")
    }

    fn cost(m: &ModelObj) -> Map<String, Value> {
        rec(m.get("cost")).cloned().unwrap_or_default()
    }

    #[test]
    fn openrouter는_가격과_장문구간과_도구선택을_변환한다() {
        let http = fake(
            &json!({"data":[
                {"id":"a/b","supported_parameters":["tools","reasoning"],"architecture":{"modality":"text->image"},
                 "pricing":{"prompt":"0.000001","completion":"0.000002","overrides":[{"min_prompt_tokens":1_000_000,"prompt":"0.000003","completion":"0.000006"}]},
                 "context_length":256000,"top_provider":{"max_completion_tokens":64000}},
                {"id":"c/d","supported_parameters":[]}
            ]})
            .to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "openrouter", None, None).unwrap().unwrap();
        let models = f().unwrap();
        assert_eq!(models.len(), 1);
        let m = &models[0];
        assert_eq!((st(m, "id"), st(m, "api"), st(m, "provider")), ("a/b", "openai-completions", "openrouter"));
        assert_eq!((m["reasoning"].clone(), m["input"].clone()), (Value::from(true), json!(["text", "image"])));
        let c = cost(m);
        assert_eq!((c["input"].clone(), c["output"].clone(), c["cacheRead"].clone()), (json!(1), json!(2), json!(0)));
        assert_eq!((nf(m, "contextWindow"), nf(m, "maxTokens")), (256_000.0, 64_000.0));
        // `tool_choice`가 없으면 compat에 도구 선택 불가를 단다.
        assert_eq!(m["compat"], json!({"supportsToolChoice": false}));
        let lcp = rec(m.get("longContextPricing")).unwrap();
        assert_eq!(lcp["threshold"], json!(1_000_000));
        let lc = rec(lcp.get("cost")).unwrap();
        assert_eq!((lc["input"].clone(), lc["output"].clone(), lc["cacheRead"].clone()), (json!(3), json!(6), json!(0)));
        // `tools`가 없는 항목은 걸러진다.
        let urls = http.seen.lock().unwrap();
        assert_eq!(urls[0].0, "https://openrouter.ai/api/v1/models");
    }

    #[test]
    fn kilo는_중첩_가격과_입력종류를_변환한다() {
        let http = fake(
            &json!({"data":[{"id":"x/y","supported_parameters":["reasoning"],"architecture":{"input_modalities":["text","image"]},
                "pricing":{"prompt":"0.0000005","completion":"0.0000015","input_cache_read":"0.0000001"},
                "top_provider":{"max_completion_tokens":32000},"context_length":128000}]})
            .to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "kilo", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        let m = &models[0];
        let c = cost(m);
        assert_eq!((c["input"].clone(), c["output"].clone(), c["cacheRead"].clone(), c["cacheWrite"].clone()), (json!(0.5), json!(1.5), json!(0.09999999999999999), json!(0)));
        // 위 cacheRead는 JS와 같은 부동소수 곱(1e-7 × 1e6)의 결과다.
        assert_eq!((m["reasoning"].clone(), m["input"].clone()), (Value::from(true), json!(["text", "image"])));
        assert_eq!((nf(m, "contextWindow"), nf(m, "maxTokens")), (128_000.0, 32_000.0));
        assert_eq!(st(m, "baseUrl"), "https://api.kilo.ai/api/gateway");
    }

    #[test]
    fn vercel은_조회주소에_v1을_붙이고_모델주소는_뗀다() {
        let http = fake(
            &json!({"data":[
                {"id":"anthropic/claude-sonnet-4-6","tags":["tool-use","reasoning","vision"],
                 "pricing":{"input":"3","output":"15"},"context_window":1000000,"max_tokens":64000},
                {"id":"x/no-tools","tags":["vision"]}
            ]})
            .to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "vercel-ai-gateway", None, Some("https://ai-gateway.vercel.sh/v1/".into())).unwrap().unwrap();
        let models = f().unwrap();
        assert_eq!(models.len(), 1);
        let m = &models[0];
        assert_eq!((st(m, "api"), st(m, "baseUrl")), ("anthropic-messages", "https://ai-gateway.vercel.sh"));
        assert_eq!((m["reasoning"].clone(), m["input"].clone()), (Value::from(true), json!(["text", "image"])));
        let c = cost(m);
        assert_eq!((c["input"].clone(), c["output"].clone()), (json!(3_000_000), json!(15_000_000)));
        assert_eq!(http.seen.lock().unwrap()[0].0, "https://ai-gateway.vercel.sh/v1/models");
        // 정규화 함수 자체도 확인한다.
        assert_eq!(normalize_vercel_ai_gateway_base_urls(None), ("https://ai-gateway.vercel.sh".into(), "https://ai-gateway.vercel.sh/v1".into()));
    }

    #[test]
    fn zenmux는_anthropic_모델을_다른_api와_주소로_보낸다() {
        let http = fake(
            &json!({"data":[
                {"id":"anthropic/claude-x","owned_by":"Anthropic","display_name":"Claude X",
                 "capabilities":{"reasoning":true},"input_modalities":["text","image"],
                 "pricings":{"prompt":[{"value":"1.5"}],"input_cache_write_1_h":[{"value":3}],"input_cache_write_5_min":[{"value":2}]},
                 "context_length":200000,"max_completion_tokens":64000},
                {"id":"openai/gpt-x","owned_by":"openai","pricings":{"prompt":[{"value":"0.5"}]}}
            ]})
            .to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "zenmux", Some("z".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        assert_eq!(models.len(), 2);
        let a = models.iter().find(|m| st(m, "id") == "anthropic/claude-x").unwrap();
        assert_eq!((st(a, "api"), st(a, "baseUrl"), st(a, "name")), ("anthropic-messages", "https://zenmux.ai/api/anthropic", "Claude X"));
        assert_eq!((a["reasoning"].clone(), a["input"].clone()), (Value::from(true), json!(["text", "image"])));
        let c = cost(a);
        assert_eq!((c["input"].clone(), c["cacheWrite"].clone()), (json!(1.5), json!(3)));
        let o = models.iter().find(|m| st(m, "id") == "openai/gpt-x").unwrap();
        assert_eq!((st(o, "api"), st(o, "baseUrl")), ("openai-completions", "https://zenmux.ai/api/v1"));
        // 주소 도우미도 확인한다.
        assert_eq!(to_zenmux_anthropic_base_url("https://zenmux.ai/api/v1/"), "https://zenmux.ai/api/anthropic");
        assert_eq!(to_zenmux_anthropic_base_url("not a url"), ZENMUX_ANTHROPIC_BASE_URL);
        // 키가 없으면 Some(None).
        assert!(fetcher(http.clone(), &mk_dev(http.clone()), "zenmux", None, None).unwrap().is_none());
    }

    #[test]
    fn opengateway는_번들기준을_빌리고_ultrafast를_원류로_푼다() {
        let http = fake(
            &json!({"data":[{"id":"openai/gpt-4o-ultrafast","context_window":999000,"max_output_tokens":7777}]}).to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "opengateway", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        let m = &models[0];
        // 번들에 `openai/gpt-4o`만 있어도 `-ultrafast`는 그 기준을 빌린다.
        assert_eq!((st(m, "id"), st(m, "name"), st(m, "provider")), ("openai/gpt-4o-ultrafast", "GPT-4o", "opengateway"));
        assert_eq!((st(m, "api"), st(m, "baseUrl")), ("openai-completions", "https://apis.opengateway.ai/v1"));
        assert_eq!((nf(m, "contextWindow"), nf(m, "maxTokens")), (999_000.0, 7_777.0));
    }

    #[test]
    fn bizrouter는_백만토큰_가격과_표시이름을_쓴다() {
        let http = fake(
            &json!({"data":[{"id":"openai/gpt-4o","display_name":"GPT 4o","context_length":200000,"max_output_tokens":8192,
                "input_modalities":["text"],"input_price_per_1m_usd":"2.75","output_price_per_1m_usd":"11","input_price_per_1m_usd_x":-1}]})
            .to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "bizrouter", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        let m = &models[0];
        assert_eq!(st(m, "name"), "GPT 4o");
        assert_eq!((nf(m, "contextWindow"), nf(m, "maxTokens")), (200_000.0, 8_192.0));
        assert_eq!(m["input"], json!(["text"]));
        let c = cost(m);
        assert_eq!((c["input"].clone(), c["output"].clone()), (json!(2.75), json!(11)));
        // 캐시 가격은 번들 기준을 따른다.
        assert_eq!(c["cacheRead"], json!(1.25));
        assert_eq!((st(m, "provider"), st(m, "baseUrl")), ("bizrouter", "https://api.bizrouter.ai/v1"));
    }

    #[test]
    fn nanogpt는_thinking파생을_걸러_원본을_추론가능으로_단다() {
        let http = fake(
            &json!({"data":[{"id":"m-a"},{"id":"m-a:thinking"},{"id":"m-b-embedding"}]}).to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "nanogpt", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!((st(&models[0], "id"), models[0]["reasoning"].clone()), ("m-a", Value::from(true)));
        // `:수준`이 붙은 파생도 걸러진다.
        assert_eq!(nano_gpt_thinking_suffix_index("m:thinking:x"), Some(1));
        assert!(!is_likely_nano_gpt_text_model_id("some-vision-m"));
    }

    #[test]
    fn fireworks는_전선id를_공개id로_바꾸고_models_dev기준을_빌린다() {
        let dev_payload = json!({"deepinfra":{"models":{"deepseek-v3.1":{
            "tool_call":true,"name":"DeepSeek V3.1","reasoning":true,
            "limit":{"context":128000,"output":65536},"cost":{"input":0.3,"output":0.88,"cache_read":0,"cache_write":0},
            "modalities":{"input":["text"]}}}}});
        let list_payload = json!({"data":[
            {"id":"accounts/fireworks/models/deepseek-v3p1","supports_chat":true,"supports_tools":true,"supports_image_input":true},
            {"id":"accounts/fireworks/models/skip-me","supports_chat":true,"supports_tools":false}
        ]});
        let http = Arc::new(FakeHttp {
            seen: Mutex::new(Vec::new()),
            reply: Box::new(move |url| {
                if url.contains("api.json") {
                    (200, dev_payload.to_string())
                } else {
                    (200, list_payload.to_string())
                }
            }),
        });
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "fireworks", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        assert_eq!(models.len(), 1);
        let m = &models[0];
        // `deepseek-v3p1` → `deepseek-v3.1` 공개 id, models.dev의 deepinfra 기준을 빌린다.
        assert_eq!((st(m, "id"), st(m, "name"), st(m, "provider"), st(m, "api")), ("deepseek-v3.1", "DeepSeek V3.1", "fireworks", "openai-completions"));
        assert_eq!((m["reasoning"].clone(), m["input"].clone()), (Value::from(true), json!(["text", "image"])));
        let c = cost(m);
        assert_eq!((c["input"].clone(), c["output"].clone()), (json!(0.3), json!(0.88)));
        assert_eq!((nf(m, "contextWindow"), nf(m, "maxTokens")), (128_000.0, 65_536.0));
        assert_eq!(st(m, "baseUrl"), "https://api.fireworks.ai/inference/v1");
        assert_eq!(to_fireworks_public_model_id("accounts/fireworks/models/llama-v3p3-70b"), "llama-v3.3-70b");
    }

    #[test]
    fn commandcode는_claude를_anthropic으로_나머지는_compat으로_보낸다() {
        let http = fake(
            &json!({"data":[{"id":"zai-org/GLM-5.3"},{"id":"anthropic/claude-sonnet"}]}).to_string(),
        );
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "commandcode-goat", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        assert_eq!(models.len(), 2);
        let g = models.iter().find(|m| st(m, "id") == "zai-org/GLM-5.3").unwrap();
        assert_eq!((st(g, "api"), st(g, "baseUrl")), ("openai-completions", "https://api.commandcode.ai/provider/v1"));
        assert_eq!(
            g["compat"],
            json!({"supportsStore":false,"supportsDeveloperRole":false,"supportsReasoningEffort":false,"maxTokensField":"max_tokens","reasoningContentField":"reasoning_content"})
        );
        let c = models.iter().find(|m| st(m, "id") == "anthropic/claude-sonnet").unwrap();
        assert_eq!((st(c, "api"), st(c, "baseUrl")), ("anthropic-messages", "https://api.commandcode.ai/provider"));
        assert!(is_commandcode_claude("claude") && !is_commandcode_claude("xclaude-y") && is_commandcode_claude("a/CLAUDE-b"));
    }

    #[test]
    fn opencode_zen은_번들_anthropic모델의_v1을_뗀다() {
        let http = fake(&json!({"data":[{"id":"claude-sonnet-4-6"}]}).to_string());
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "opencode-zen", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        let m = &models[0];
        // 번들 기준이 anthropic-messages라 끝의 `/v1`을 뗀다.
        assert_eq!((st(m, "api"), st(m, "baseUrl")), ("anthropic-messages", "https://opencode.ai/zen"));
        assert_eq!(st(m, "name"), "Anthropic Sonnet 4.6");
    }

    #[test]
    fn opencode_go는_공식표로_이름과_한도를_덮는다() {
        let http = fake(&json!({"data":[{"id":"union-alpha","name":"Remote Name"}]}).to_string());
        let dev = mk_dev(http.clone());
        let f = fetcher(http.clone(), &dev, "opencode-go", Some("k".into()), None).unwrap().unwrap();
        let models = f().unwrap();
        let m = &models[0];
        assert_eq!((st(m, "id"), st(m, "name")), ("union-alpha", "Union Alpha Free"));
        assert_eq!((m["reasoning"].clone(), m["input"].clone()), (Value::from(true), json!(["text", "image"])));
        assert_eq!((nf(m, "contextWindow"), nf(m, "maxTokens")), (262_144.0, 131_072.0));
        // 공식 모델 생성기의 api 해석(union-alpha → anthropic-messages, bare base).
        let officials = create_opencode_go_official_models();
        let ua = officials.iter().find(|m| st(m, "id") == "union-alpha").unwrap();
        assert_eq!((st(ua, "api"), st(ua, "baseUrl")), ("anthropic-messages", "https://opencode.ai/zen/go"));
        let ds = officials.iter().find(|m| st(m, "id") == "deepseek-v4-pro").unwrap();
        assert_eq!((st(ds, "api"), st(ds, "baseUrl")), ("openai-completions", "https://opencode.ai/zen/go/v1"));
    }

    #[test]
    fn models_dev_지도는_설명자_규칙으로_공급자를_해석한다() {
        let payload = json!({
            "zenmux": {"models": {
                "anthropic/claude-z": {"tool_call": true, "name": "Z", "limit": {"context": 1, "output": 2}},
                "gpt-z": {"tool_call": true, "name": "G", "provider": {"npm": "@ai-sdk/openai"}}
            }},
            "github-copilot": {"models": {
                "claude-haiku-4.5": {"tool_call": true, "name": "H", "limit": {"context": 10, "output": 20}},
                "old-deprecated": {"tool_call": true, "status": "deprecated"}
            }},
            "amazon-bedrock": {"models": {
                "anthropic.claude-sonnet-4-5": {"tool_call": true, "name": "S", "limit": {"context": 5, "output": 6}}
            }}
        });
        let models = map_models_dev_to_models(&payload);
        let z = models.iter().find(|m| st(m, "id") == "anthropic/claude-z").unwrap();
        assert_eq!((st(z, "api"), st(z, "baseUrl"), st(z, "provider")), ("anthropic-messages", "https://zenmux.ai/api/anthropic", "zenmux"));
        let g = models.iter().find(|m| st(m, "id") == "gpt-z").unwrap();
        assert_eq!((st(g, "api"), st(g, "baseUrl")), ("openai-completions", "https://zenmux.ai/api/v1"));
        let h = models.iter().find(|m| st(m, "id") == "claude-haiku-4.5").unwrap();
        assert_eq!((st(h, "api"), st(h, "baseUrl"), st(h, "provider")), ("anthropic-messages", "https://api.githubcopilot.com", "github-copilot"));
        assert_eq!(h["headers"], json!({"User-Agent": "opencode/1.3.15"}));
        assert!(models.iter().all(|m| st(m, "id") != "old-deprecated"));
        // bedrock은 리전 접두 id + EU 파생을 낸다.
        let ids: Vec<&str> = models.iter().map(|m| st(m, "id")).filter(|i| i.contains("claude-sonnet")).collect();
        assert_eq!(ids, ["global.anthropic.claude-sonnet-4-5", "eu.anthropic.claude-sonnet-4-5"]);
        // #7778: Fable 5.2는 us./global. 프로파일 전용(베어·EU 없음), Fable 5.1은 EU 없음.
        let fable_payload = json!({
            "amazon-bedrock": {"models": {
                "anthropic.claude-fable-5-2": {"tool_call": true, "name": "Claude Fable 5.2", "limit": {"context": 1000000, "output": 128000}},
                "anthropic.claude-fable-5-1": {"tool_call": true, "name": "Claude Fable 5.1", "limit": {"context": 1000000, "output": 128000}}
            }}
        });
        let fable_models = map_models_dev_to_models(&fable_payload);
        let fable_ids: Vec<&str> = fable_models.iter().map(|m| st(m, "id")).collect();
        assert!(fable_ids.contains(&"us.anthropic.claude-fable-5-2"));
        assert!(fable_ids.contains(&"global.anthropic.claude-fable-5-2"));
        assert!(!fable_ids.contains(&"anthropic.claude-fable-5-2"));
        assert!(!fable_ids.contains(&"eu.anthropic.claude-fable-5-2"));
        assert!(fable_ids.contains(&"anthropic.claude-fable-5-1"));
        assert!(!fable_ids.contains(&"eu.anthropic.claude-fable-5-1"));
        // 참조 지도는 더 큰 contextWindow를 고른다.
        let payload2 = json!({
            "xai": {"models": {"same-id": {"tool_call": true, "name": "S", "limit": {"context": 10, "output": 5}}}},
            "mistral": {"models": {"same-id": {"tool_call": true, "name": "S", "limit": {"context": 20, "output": 5}}}}
        });
        let refs = create_models_dev_reference_map(&map_models_dev_to_models(&payload2));
        assert_eq!(nf(&refs["same-id"], "contextWindow"), 20.0);
    }
}

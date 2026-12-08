//! 모델 객체 보정. 원본 `ai/src/model-thinking.ts`의 `enrichModelThinking`·`refreshModelThinking`·`applyGeneratedModelPolicies`,
//! `model-pricing.ts`의 `applyOpenAIModelPricing`·`applyAnthropicModelPricing`, `context-cap-policy.ts`의 `applyFinalCodexGpt56ContextCap`,
//! `model-manager.ts`의 `passModelList`·`normalizeModelList`.
//!
//! 모델은 JSON 객체(`ModelObj`, 키 삽입 순서 유지)로 다룬다. 원본이 `models.db`에 JSON.stringify한 바이트를 그대로 되풀이해야
//! 하기 때문이다(`model_json`). 값이 `Null`인 속성은 JS의 `undefined`(직렬화에서 빠짐)로 쓴다.
//!
//! 미구현(해당 공급자를 이 모듈의 경로로 다루지 않는다): Bedrock Claude 프롬프트 캐시 판정(`supportsBedrockClaudePromptCaching`)의 비용 0 처리.

use crate::catalog::{self, completions_compat};
use crate::model_json::{ModelObj, num, sanitize_model_display_name};
use gjc_core::Api;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
const DEFAULT_REASONING: &[&str] = &["minimal", "low", "medium", "high"];
const DEFAULT_WITH_XHIGH: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];
const DEFAULT_WITH_MAX: &[&str] = &["minimal", "low", "medium", "high", "max"];
const DEFAULT_WITH_XHIGH_AND_MAX: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
const ANTHROPIC_HAIKU_5_5: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const GEMINI_3_PRO: &[&str] = &["low", "high"];
const GEMINI_3_FLASH: &[&str] = &["minimal", "low", "medium", "high"];
const GEMINI_3_7_FLASH: &[&str] = &["low", "medium", "high"];
const GPT_5_2_PLUS: &[&str] = &["low", "medium", "high", "xhigh"];
const GPT_5_6_PLUS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const KIMI_K3: &[&str] = &["low", "high", "max"];
const DEEPSEEK_V4_FLASH_0731: &[&str] = &["low", "high", "max"];
const ALIBABA_GLM_53: &[&str] = &["low", "high", "max"];
const GROK_4_5: &[&str] = &["low", "medium", "high"];
const GROK_4_6_PLUS: &[&str] = &["low", "medium", "high", "xhigh"];
const GROK_4_20: &[&str] = &["minimal", "low", "medium", "high"];
const GPT_5_1_CODEX_MINI: &[&str] = &["medium", "high"];
const ALIBABA_DEEPSEEK_V4_PINNED: [(&str, &str); 3] = [
    ("deepseek-v4-flash-0731", "DeepSeek V4 Flash 0731"),
    ("deepseek-v4-pro-0813", "DeepSeek V4 Pro 0813"),
    ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
];
const GROK_4_20_REASONING_IDS: [&str; 3] = ["grok-4.20-0309-reasoning", "grok-4.20-beta-latest-reasoning", "grok-4.20-multi-agent-beta-latest"];
const CODEX_GENERIC_CONTEXT_WINDOW: f64 = 272_000.0;
const CODEX_GPT_5_6_ENFORCED: f64 = 372_000.0;
const CODEX_GPT_5_6_IDS: [&str; 4] = ["gpt-5.6", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"];

// ---------------------------------------------------------------------------
// 필드 접근
// ---------------------------------------------------------------------------

fn st<'a>(m: &'a ModelObj, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or("")
}
fn bo(m: &ModelObj, k: &str) -> bool {
    m.get(k).and_then(Value::as_bool).unwrap_or(false)
}
fn nf(m: &ModelObj, k: &str) -> f64 {
    m.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}
fn cost_of(m: &ModelObj, k: &str) -> f64 {
    m.get("cost").and_then(|c| c.get(k)).and_then(Value::as_f64).unwrap_or(0.0)
}
fn set_cost(m: &mut ModelObj, input: f64, output: f64, cache_read: f64, cache_write: f64) {
    let mut c = Map::new();
    c.insert("input".into(), num(input));
    c.insert("output".into(), num(output));
    c.insert("cacheRead".into(), num(cache_read));
    c.insert("cacheWrite".into(), num(cache_write));
    m.insert("cost".into(), Value::Object(c));
}
/// 객체 안의 한 비용 칸만 바꾼다(원본 `model.cost.cacheRead = …`).
fn set_cost_field(m: &mut ModelObj, k: &str, v: f64) {
    if let Some(Value::Object(c)) = m.get_mut("cost") {
        c.insert(k.into(), num(v));
    }
}
/// JS `delete model.k`.
fn del(m: &mut ModelObj, k: &str) {
    m.shift_remove(k);
}
/// JS `model.k = undefined`(자리는 두고 직렬화에서만 빠진다).
fn undef(m: &mut ModelObj, k: &str) {
    if m.contains_key(k) {
        m.insert(k.into(), Value::Null);
    }
}
fn is_undef(m: &ModelObj, k: &str) -> bool {
    m.get(k).is_none_or(Value::is_null)
}
fn compat_merge(m: &mut ModelObj, add: &[(&str, Value)]) {
    let mut c = m.get("compat").and_then(Value::as_object).cloned().unwrap_or_default();
    for (k, v) in add {
        c.insert((*k).into(), v.clone());
    }
    m.insert("compat".into(), Value::Object(c));
}

// ---------------------------------------------------------------------------
// 모델 id 해석
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
struct SemVer {
    major: u32,
    minor: u32,
    patch: u32,
}

/// 원본 `precomputeTable`: `M`, `M.m`, `M-m`(M 0..9, m 0..10)만 해석한다.
fn parse_semver(v: &str) -> Option<SemVer> {
    let canon = |s: &str, max: u32| -> Option<u32> {
        let n: u32 = s.parse().ok()?;
        (n <= max && n.to_string() == s).then_some(n)
    };
    let parts: Vec<&str> = v.split(['.', '-']).collect();
    match parts.as_slice() {
        [a] => Some(SemVer { major: canon(a, 9)?, minor: 0, patch: 0 }),
        [a, b] if v.matches(['.', '-']).count() == 1 => Some(SemVer { major: canon(a, 9)?, minor: canon(b, 10)?, patch: 0 }),
        _ => None,
    }
}

fn cmp_semver(l: Option<SemVer>, r: Option<SemVer>) -> i64 {
    match (l, r) {
        (Some(l), Some(r)) => {
            if l.major != r.major {
                i64::from(l.major) - i64::from(r.major)
            } else if l.minor != r.minor {
                i64::from(l.minor) - i64::from(r.minor)
            } else {
                i64::from(l.patch) - i64::from(r.patch)
            }
        }
        (l, r) => i64::from(l.is_some()) - i64::from(r.is_some()),
    }
}
fn gte(l: SemVer, r: &str) -> bool {
    cmp_semver(Some(l), parse_semver(r)) >= 0
}
fn eq(l: SemVer, r: &str) -> bool {
    cmp_semver(Some(l), parse_semver(r)) == 0
}

enum Parsed {
    Gemini { kind: String, version: SemVer },
    Anthropic { kind: String, version: SemVer },
    OpenAi { variant: String, version: SemVer },
    Unknown,
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("정규식"))
}

fn canonical_id(id: &str) -> &str {
    id.rsplit_once('/').map_or(id, |(_, t)| t)
}

fn parse_known_model(model_id: &str) -> Parsed {
    static GEMINI: OnceLock<Regex> = OnceLock::new();
    static ANTHROPIC: OnceLock<Regex> = OnceLock::new();
    static OPENAI: OnceLock<Regex> = OnceLock::new();
    let id = canonical_id(model_id);
    // Gemini
    let g = id.strip_suffix("-preview").unwrap_or(id);
    if let Some(c) = re(&GEMINI, r"gemini-([0-9]+(?:\.[0-9]+){0,2})-(pro|flash|argon|carbon)\b").captures(g)
        && let Some(version) = parse_semver(&c[1])
    {
        return Parsed::Gemini { kind: c[2].to_string(), version };
    }
    if let Some(c) = re(&ANTHROPIC, r"claude-(opus|sonnet|fable|haiku)-([0-9]{1,2}(?:[.-][0-9]{1,2}){0,2})\b").captures(id)
        && let Some(version) = parse_semver(&c[2])
    {
        // Haiku는 5세대부터만 인식한다.
        if !(&c[1] == "haiku" && !gte(version, "5.0")) {
            return Parsed::Anthropic { kind: c[1].to_string(), version };
        }
    }
    if let Some(c) = re(&OPENAI, r"gpt-([0-9]+(?:\.[0-9]+){0,2})(?:-(astra|codex-spark|codex-mini|codex-max|codex|luna|mini|max|nano|sol|terra))?$").captures(id)
        && let Some(version) = parse_semver(&c[1])
    {
        return Parsed::OpenAi { variant: c.get(2).map_or("base", |m| m.as_str()).to_string(), version };
    }
    Parsed::Unknown
}

/// 원본 `parseGrokGeneration`: `grok-M[.m][-접미]`.
fn parse_grok_generation(model_id: &str) -> Option<(u32, u32)> {
    static GROK: OnceLock<Regex> = OnceLock::new();
    let id = model_id.strip_prefix("x-ai/").unwrap_or(model_id);
    let c = re(&GROK, r"^grok-([1-9][0-9]?)(?:\.(0|[1-9][0-9]?))?(?:-(latest|preview|[0-9]{8}|reasoning|[0-9]{4}-reasoning|beta-latest-reasoning|multi-agent-beta-latest))?$").captures(id)?;
    Some((c[1].parse().ok()?, c.get(2).map_or(0, |m| m.as_str().parse().unwrap_or(0))))
}

/// 원본 `isProductionXaiApiUrl`.
fn is_production_xai_api_url(base_url: &str) -> bool {
    if base_url.chars().any(|c| (c as u32) <= 0x20 || c as u32 == 0x7f || matches!(c, '?' | '#' | '\\')) {
        return false;
    }
    let Some(scheme_end) = base_url.find("://") else { return false };
    if !base_url[..scheme_end].eq_ignore_ascii_case("https") || scheme_end != 5 {
        return false;
    }
    let tail = &base_url[8..];
    let authority = tail.split('/').next().unwrap_or("");
    let a = authority.to_ascii_lowercase();
    a == "api.x.ai" || a == "api.x.ai:443"
}

/// 원본 `parseDirectXaiReasoningEffortGeneration`.
fn direct_xai_generation(m: &ModelObj) -> Option<(u32, u32)> {
    if st(m, "provider") != "xai" || st(m, "api") != "openai-completions" || !is_production_xai_api_url(st(m, "baseUrl")) || st(m, "id").contains('/') {
        return None;
    }
    let g = parse_grok_generation(st(m, "id"))?;
    (g.0 > 4 || (g.0 == 4 && g.1 >= 5)).then_some(g)
}

// ---------------------------------------------------------------------------
// MiniMax·추론 조절 판정
// ---------------------------------------------------------------------------

/// 원본 `getMiniMaxThinkingMode`. `Some("toggle" | "always-on")`.
fn minimax_mode(m: &ModelObj) -> Option<&'static str> {
    let provider = st(m, "provider");
    let api = st(m, "api");
    let direct = (api == "anthropic-messages" && (provider == "minimax" || provider == "minimax-cn")) || (api == "openai-completions" && (provider == "minimax-code" || provider == "minimax-code-cn"));
    if !direct {
        return None;
    }
    let base = st(m, "baseUrl");
    let (scheme, rest) = base.split_once("://")?;
    if rest.contains(['?', '#', '@']) {
        return None;
    }
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let want_host = if provider.ends_with("-cn") { "api.minimaxi.com" } else { "api.minimax.io" };
    if !scheme.eq_ignore_ascii_case("https") || !(host.eq_ignore_ascii_case(want_host) || host.eq_ignore_ascii_case(&format!("{want_host}:443"))) {
        return None;
    }
    let path = path.trim_end_matches('/');
    let valid = if api == "anthropic-messages" { path == "/anthropic" || path == "/anthropic/v1" } else { path == "/v1" };
    if !valid {
        return None;
    }
    let id = st(m, "id");
    if id == "MiniMax-M3" || id == "MiniMax-M3[1m]" {
        return Some("toggle");
    }
    static M2: OnceLock<Regex> = OnceLock::new();
    re(&M2, r"^MiniMax-M2(?:[.\-\[]|$)").is_match(id).then_some("always-on")
}

/// 원본 `modelSupportsReasoningControl`.
fn supports_reasoning_control(m: &ModelObj) -> bool {
    if !bo(m, "reasoning") {
        return false;
    }
    if let Some(mode) = minimax_mode(m) {
        return mode == "toggle";
    }
    match catalog::convert_value(&Value::Object(m.clone())).and_then(|l| l.model) {
        Some(model) => catalog::supports_reasoning_control(&model),
        // 해석 못 하는 api는 원본의 마지막 `return true`.
        None => true,
    }
}

// ---------------------------------------------------------------------------
// thinking 추론
// ---------------------------------------------------------------------------

fn thinking_value(mode: &str, min: &str, max: &str, default: Option<&str>, levels: Option<&[&str]>) -> Value {
    let mut t = Map::new();
    t.insert("mode".into(), Value::from(mode));
    t.insert("minLevel".into(), Value::from(min));
    t.insert("maxLevel".into(), Value::from(max));
    if let Some(d) = default {
        t.insert("defaultLevel".into(), Value::from(d));
    }
    if let Some(l) = levels {
        t.insert("levels".into(), Value::Array(l.iter().map(|x| Value::from(*x)).collect()));
    }
    Value::Object(t)
}

fn effort_index(e: &str) -> Option<usize> {
    EFFORTS.iter().position(|x| *x == e)
}

/// 원본 `expandEffortRange`.
fn expand_effort_range(t: &Value) -> Vec<String> {
    if let Some(l) = t.get("levels").and_then(Value::as_array)
        && !l.is_empty()
    {
        return l.iter().filter_map(Value::as_str).map(str::to_string).collect();
    }
    let min = t.get("minLevel").and_then(Value::as_str).and_then(effort_index);
    let max = t.get("maxLevel").and_then(Value::as_str).and_then(effort_index);
    match (min, max) {
        (Some(a), Some(b)) if a <= b => EFFORTS[a..=b].iter().map(|s| (*s).to_string()).collect(),
        _ => Vec::new(),
    }
}

/// 원본 `normalizeThinkingConfig`.
fn normalize_thinking(t: Option<&Value>) -> Option<Value> {
    let t = t.filter(|t| t.is_object())?;
    (!expand_effort_range(t).is_empty()).then(|| t.clone())
}

fn infer_anthropic_efforts(kind: &str, version: SemVer, m: &ModelObj) -> Vec<&'static str> {
    let api = st(m, "api");
    if (api == "anthropic-messages" || api == "bedrock-converse-stream") && gte(version, "4.6") {
        if kind == "haiku" && gte(version, "5.5") {
            return ANTHROPIC_HAIKU_5_5.to_vec();
        }
        if kind == "fable" {
            // Fable 5.2+ on Anthropic Messages supports both xhigh and max; 5.0/5.1 support xhigh.
            // Bedrock Converse lacks xhigh but supports max for Fable 5+.
            if api == "anthropic-messages" {
                return if gte(version, "5.2") {
                    DEFAULT_WITH_XHIGH_AND_MAX.to_vec()
                } else {
                    DEFAULT_WITH_XHIGH.to_vec()
                };
            }
            return DEFAULT_WITH_MAX.to_vec();
        }
        // Opus 4.7+·Sonnet 5는 Messages API에서 xhigh·max를 모두 둔다.
        let real_xhigh = api == "anthropic-messages" && ((kind == "opus" && gte(version, "4.7")) || (kind == "sonnet" && gte(version, "5.0")));
        if real_xhigh {
            return DEFAULT_WITH_XHIGH_AND_MAX.to_vec();
        }
        if kind == "opus" {
            return DEFAULT_WITH_MAX.to_vec();
        }
        return DEFAULT_REASONING.to_vec();
    }
    infer_fallback_efforts(m)
}

fn infer_fallback_efforts(m: &ModelObj) -> Vec<&'static str> {
    let id = st(m, "id");
    if id.rsplit('/').next().unwrap_or("").to_lowercase() == "muse-spark-1.2" {
        return DEFAULT_WITH_XHIGH.to_vec();
    }
    let api = st(m, "api");
    if api == "anthropic-messages" {
        return DEFAULT_WITH_XHIGH.to_vec();
    }
    if st(m, "name").contains("deepseek-v4") {
        return DEFAULT_WITH_XHIGH.to_vec();
    }
    if api == "bedrock-converse-stream" {
        return DEFAULT_REASONING.to_vec();
    }
    if api == "openai-completions" {
        if st(m, "provider") == "omlx" {
            return vec!["low", "medium", "high"];
        }
        if let Some(model) = catalog::convert_value(&Value::Object(m.clone())).and_then(|l| l.model) {
            let (format, effort) = completions_compat(&model);
            if format == "openai" && effort {
                return DEFAULT_WITH_XHIGH.to_vec();
            }
        }
        return DEFAULT_REASONING.to_vec();
    }
    if api == "openai-responses" || api == "openai-codex-responses" {
        return DEFAULT_WITH_XHIGH.to_vec();
    }
    DEFAULT_REASONING.to_vec()
}

fn infer_supported_efforts(parsed: &Parsed, m: &ModelObj) -> Vec<&'static str> {
    let id = st(m, "id");
    let provider = st(m, "provider");
    if let Some((major, minor)) = direct_xai_generation(m) {
        if major == 4 && minor >= 6 && !GROK_4_20_REASONING_IDS.contains(&id) {
            return GROK_4_6_PLUS.to_vec();
        }
        if GROK_4_20_REASONING_IDS.contains(&id) {
            return GROK_4_20.to_vec();
        }
        return GROK_4_5.to_vec();
    }
    if provider == "kimi-code" && id == "k3" {
        return KIMI_K3.to_vec();
    }
    if provider == "alibaba-token-plan" && ALIBABA_DEEPSEEK_V4_PINNED.iter().any(|(i, _)| *i == id) {
        return DEEPSEEK_V4_FLASH_0731.to_vec();
    }
    if provider == "alibaba-token-plan" && id == "glm-5.3" {
        return ALIBABA_GLM_53.to_vec();
    }
    if provider == "glm-zcode" && (id == "glm-5.3" || id == "glm-5.3-flash") {
        return DEFAULT_WITH_XHIGH_AND_MAX.to_vec();
    }
    match parsed {
        Parsed::OpenAi { variant, version } => {
            if variant == "codex-mini" && eq(*version, "5.1") {
                GPT_5_1_CODEX_MINI.to_vec()
            } else if gte(*version, "5.6") {
                GPT_5_6_PLUS.to_vec()
            } else if gte(*version, "5.2") {
                GPT_5_2_PLUS.to_vec()
            } else {
                DEFAULT_REASONING.to_vec()
            }
        }
        Parsed::Gemini { kind, version } => {
            if !gte(*version, "3.0") {
                DEFAULT_REASONING.to_vec()
            } else if kind == "pro" {
                GEMINI_3_PRO.to_vec()
            } else if gte(*version, "3.7") {
                GEMINI_3_7_FLASH.to_vec()
            } else {
                GEMINI_3_FLASH.to_vec()
            }
        }
        Parsed::Anthropic { kind, version } => infer_anthropic_efforts(kind, *version, m),
        Parsed::Unknown => infer_fallback_efforts(m),
    }
}

fn infer_control_mode(m: &ModelObj, parsed: &Parsed) -> &'static str {
    match st(m, "api") {
        "google-generative-ai" | "google-vertex" => match parsed {
            Parsed::Gemini { version, .. } if gte(*version, "3.0") => "google-level",
            _ => "budget",
        },
        "anthropic-messages" => {
            if let Parsed::Anthropic { version, .. } = parsed {
                if gte(*version, "4.6") {
                    return "anthropic-adaptive";
                }
                if gte(*version, "4.5") {
                    return "anthropic-budget-effort";
                }
            }
            "budget"
        }
        "bedrock-converse-stream" => {
            if let Parsed::Anthropic { kind, version } = parsed {
                if gte(*version, "4.6") && (kind == "opus" || kind == "fable" || kind == "haiku") {
                    return "anthropic-adaptive";
                }
                if gte(*version, "4.5") {
                    return "anthropic-budget-effort";
                }
            }
            "budget"
        }
        _ => "effort",
    }
}

fn infer_default_effort(m: &ModelObj, parsed: &Parsed) -> Option<&'static str> {
    let provider = st(m, "provider");
    if provider == "kimi-code" && st(m, "id") == "k3" {
        return Some("high");
    }
    if let Parsed::OpenAi { version, .. } = parsed
        && provider == "openai-codex"
        && eq(*version, "5.5")
    {
        return Some("xhigh");
    }
    if provider == "omlx" {
        return Some("medium");
    }
    if let Parsed::Anthropic { kind, version } = parsed
        && kind == "haiku"
        && ((provider == "anthropic" && st(m, "api") == "anthropic-messages" && gte(*version, "5.0")) || (provider == "amazon-bedrock" && st(m, "api") == "bedrock-converse-stream" && gte(*version, "5.5")))
    {
        return Some("medium");
    }
    None
}

/// 원본 `inferModelThinking`.
fn infer_model_thinking(m: &ModelObj) -> Value {
    if minimax_mode(m) == Some("toggle") {
        return thinking_value("effort", "high", "high", None, None);
    }
    let parsed = parse_known_model(st(m, "id"));
    let efforts = infer_supported_efforts(&parsed, m);
    let min = efforts.first().copied().unwrap_or("minimal");
    let max = efforts.last().copied().unwrap_or("high");
    let default = infer_default_effort(m, &parsed).filter(|d| efforts.contains(d));
    let expanded = effort_index(max).unwrap_or(0).saturating_sub(effort_index(min).unwrap_or(0)) + 1;
    let levels = (expanded != efforts.len()).then_some(efforts.as_slice());
    thinking_value(infer_control_mode(m, &parsed), min, max, default, levels)
}

fn is_groq_compound(m: &ModelObj) -> bool {
    st(m, "provider") == "groq" && matches!(st(m, "id"), "groq/compound" | "groq/compound-mini")
}

/// 원본 `thinkingsEqual`(둘 다 없으면 같다).
fn thinkings_equal(l: Option<&Value>, r: &Value) -> bool {
    let Some(l) = l else { return false };
    let g = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    if g(l, "mode") != g(r, "mode") || g(l, "minLevel") != g(r, "minLevel") || g(l, "maxLevel") != g(r, "maxLevel") || g(l, "defaultLevel") != g(r, "defaultLevel") {
        return false;
    }
    match (l.get("levels"), r.get("levels")) {
        (None, None) => true,
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// 원본 `enrichModelThinking`.
pub fn enrich_model_thinking(mut m: ModelObj) -> ModelObj {
    let normalized = if minimax_mode(&m).is_some() { None } else { normalize_thinking(m.get("thinking").filter(|v| !v.is_null())) };
    if is_groq_compound(&m) {
        if bo(&m, "reasoning") || normalized.is_some() {
            m.insert("reasoning".into(), Value::Bool(false));
            undef(&mut m, "thinking");
        }
        return m;
    }
    if !bo(&m, "reasoning") || !supports_reasoning_control(&m) {
        if normalized.is_some() || !is_undef(&m, "thinking") {
            undef(&mut m, "thinking");
        }
        return m;
    }
    let thinking = match &normalized {
        Some(t) => t.clone(),
        None => infer_model_thinking(&m),
    };
    if thinkings_equal(normalized.as_ref(), &thinking) {
        return m;
    }
    m.insert("thinking".into(), thinking);
    m
}

/// 원본 `#finalizeModels`(`model-registry.ts:6353`)의 thinking 단계. 선언된 thinking 복원(`#restoreDeclaredThinking`)은 호출자가 먼저 한다.
/// compat에 비어 있지 않은 `reasoningEffortMap`이 있으면 끝점이 알린 단계를 지키려고 `enrichModelThinking`을 건너뛰고,
/// thinking이 없는 추론 모델이면 그 표의 키로 thinking을 다시 만든다. 없으면 `enrichModelThinking`.
pub fn finalize_model_thinking(mut m: ModelObj) -> ModelObj {
    let keys: Vec<String> = match m.get("compat").and_then(|c| c.get("reasoningEffortMap")).and_then(Value::as_object) {
        Some(map) if !map.is_empty() => map.keys().cloned().collect(),
        _ => return enrich_model_thinking(m),
    };
    if !is_undef(&m, "thinking") || !bo(&m, "reasoning") {
        return m;
    }
    // 원본은 `effortOrder.indexOf`로 정렬한다: 모르는 키는 -1이라 앞에 오고(안정 정렬) "undefined"·"null"은 뺀다.
    let mut supported: Vec<&str> = keys.iter().map(String::as_str).filter(|k| *k != "undefined" && *k != "null").collect();
    supported.sort_by_key(|k| effort_index(k).map_or(-1, |i| i as i64));
    if supported.is_empty() {
        return m;
    }
    let default = if supported.contains(&"medium") { "medium" } else { supported[supported.len() / 2] };
    let mut t = Map::new();
    t.insert("mode".into(), Value::from("effort"));
    t.insert("minLevel".into(), Value::from(supported[0]));
    t.insert("maxLevel".into(), Value::from(supported[supported.len() - 1]));
    t.insert("defaultLevel".into(), Value::from(default));
    t.insert("levels".into(), Value::Array(supported.iter().map(|x| Value::from(*x)).collect()));
    m.insert("thinking".into(), Value::Object(t));
    m
}

/// 원본 `refreshModelThinking`: 기존 `thinking`을 버리고 규칙대로 다시 계산한다.
pub fn refresh_model_thinking(mut m: ModelObj) -> ModelObj {
    if is_groq_compound(&m) {
        if bo(&m, "reasoning") || !is_undef(&m, "thinking") {
            m.insert("reasoning".into(), Value::Bool(false));
            undef(&mut m, "thinking");
        }
        return m;
    }
    if !bo(&m, "reasoning") || !supports_reasoning_control(&m) {
        if !is_undef(&m, "thinking") {
            undef(&mut m, "thinking");
        }
        return m;
    }
    if st(&m, "api") == "antigravity-acp"
        && let Some(t) = normalize_thinking(m.get("thinking").filter(|v| !v.is_null()))
    {
        if !thinkings_equal(m.get("thinking"), &t) {
            m.insert("thinking".into(), t);
        }
        return m;
    }
    let t = infer_model_thinking(&m);
    m.insert("thinking".into(), t);
    m
}

// ---------------------------------------------------------------------------
// 생성 정책
// ---------------------------------------------------------------------------

fn long_context_value(threshold: f64, c: [f64; 4]) -> Value {
    let mut cost = Map::new();
    for (k, v) in ["input", "output", "cacheRead", "cacheWrite"].iter().zip(c) {
        cost.insert((*k).into(), num(v));
    }
    let mut o = Map::new();
    o.insert("threshold".into(), num(threshold));
    o.insert("cost".into(), Value::Object(cost));
    Value::Object(o)
}

/// 원본 `applyOpenAIModelPricing`.
fn apply_openai_pricing(m: &mut ModelObj) {
    let provider = st(m, "provider");
    if provider != "openai" && provider != "openai-codex" {
        return;
    }
    let Some((cost, long)) = gjc_ai::model_pricing::openai_tiered_pricing(st(m, "id")) else { return };
    set_cost(m, cost[0], cost[1], cost[2], cost[3]);
    m.insert("longContextPricing".into(), long_context_value(gjc_ai::model_pricing::LONG_CONTEXT_THRESHOLD, long));
}

use gjc_ai::model_pricing::round9;

/// 원본 `applyAnthropicModelPricing`(`getAnthropicLongContextPricing` 포함).
fn apply_anthropic_pricing(m: &mut ModelObj) {
    let provider = st(m, "provider").to_string();
    let api = st(m, "api").to_string();
    let id = st(m, "id").to_string();
    let first_party_sonnet_5_5 = if provider == "anthropic" {
        api == "anthropic-messages" && id == "claude-sonnet-5-5"
    } else {
        provider == "amazon-bedrock" && api == "bedrock-converse-stream" && gjc_ai::model_pricing::is_bedrock_sonnet_5_5(&id)
    };
    if first_party_sonnet_5_5 {
        let cache_read = round9(cost_of(m, "input") * gjc_ai::model_pricing::SONNET_5_5_CACHE_READ_MULTIPLIER);
        set_cost_field(m, "cacheRead", cache_read);
    }
    let base = gjc_core::ModelCost { input: cost_of(m, "input"), output: cost_of(m, "output"), cache_read: cost_of(m, "cacheRead"), cache_write: cost_of(m, "cacheWrite") };
    if let Some((threshold, c)) = gjc_ai::model_pricing::anthropic_long_context_pricing(&provider, &api, &id, &base) {
        m.insert("longContextPricing".into(), long_context_value(threshold, [c.input, c.output, c.cache_read, c.cache_write]));
    }
}

fn scrub_generated_model_name(name: &str) -> String {
    name.replace("Claude", "Anthropic").replace("claude", "anthropic").replace("Codex", "OpenAI code").replace("codex", "openai-code")
}

fn is_forced_tool_choice_incapable(id: &str) -> bool {
    static MYTHOS: OnceLock<Regex> = OnceLock::new();
    re(&MYTHOS, r"(?i)(?:^|[/.])claude-mythos(?:-|$)").is_match(id)
}

fn is_codex_gpt56_tier(m: &ModelObj) -> bool {
    CODEX_GPT_5_6_IDS.contains(&st(m, "id").to_lowercase().as_str())
}
/// 원본 `resolveCodexGpt56DiscoveryContext`(`context-cap-policy.ts:73`, 디스커버리 행은 늘 `openai-codex` 전송이다):
/// GPT-5.6 계열은 강제 창 372K, 그 밖은 양의 유한수면 그 값, 아니면 일반 창 272K.
pub fn codex_discovery_context(id: &str, raw: Option<&Value>) -> f64 {
    if CODEX_GPT_5_6_IDS.contains(&id.to_lowercase().as_str()) {
        return 372_000.0;
    }
    raw.and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(272_000.0)
}

fn is_codex_product_transport(m: &ModelObj) -> bool {
    st(m, "provider") == "openai-codex" || st(m, "api") == "openai-codex-responses"
}

fn glm_thinking() -> Value {
    thinking_value("effort", "low", "max", Some("max"), Some(&["low", "high", "max"]))
}

fn apply_generated_model_policy(m: &mut ModelObj, parsed: &Parsed) {
    apply_openai_pricing(m);
    apply_anthropic_pricing(m);
    let provider = st(m, "provider").to_string();
    let api = st(m, "api").to_string();
    let id = st(m, "id").to_string();
    if provider == "github-copilot" {
        let limits = match id.as_str() {
            "claude-opus-4.6" => Some((168_000.0, 32_000.0)),
            "gpt-5.2" | "gpt-5.4" | "gpt-5.4-mini" => Some((272_000.0, 128_000.0)),
            "grok-code-fast-1" => Some((192_000.0, 64_000.0)),
            _ => None,
        };
        if let Some((c, o)) = limits {
            m.insert("contextWindow".into(), num(c));
            m.insert("maxTokens".into(), num(o));
        }
    }
    if api == "openai-completions" && (provider == "minimax-code" || provider == "minimax-code-cn") {
        compat_merge(m, &[("supportsStore", Value::Bool(false)), ("supportsDeveloperRole", Value::Bool(false)), ("supportsReasoningEffort", Value::Bool(false)), ("reasoningContentField", Value::from("reasoning_content"))]);
        if let Some(Value::Object(c)) = m.get_mut("compat") {
            c.shift_remove("thinkingFormat");
        }
    }
    if provider == "omlx" && api == "openai-completions" {
        compat_merge(
            m,
            &[
                ("supportsStore", Value::Bool(false)),
                ("supportsDeveloperRole", Value::Bool(false)),
                ("supportsReasoningEffort", Value::Bool(true)),
                ("thinkingFormat", Value::from("qwen-chat-template")),
                ("reasoningContentField", Value::from("reasoning_content")),
            ],
        );
    }
    let scrubbed = scrub_generated_model_name(st(m, "name"));
    m.insert("name".into(), Value::from(scrubbed));
    if api == "openai-completions" && provider == "opencode-go" && (id == "deepseek-v4-flash" || id == "deepseek-v4-pro") {
        compat_merge(m, &[("supportsToolChoice", Value::Bool(false)), ("reasoningContentField", Value::from("reasoning_content")), ("requiresReasoningContentForToolCalls", Value::Bool(true))]);
    }
    // 원본 `inferGeneratedApplyPatchToolType`.
    let patch_type = match parsed {
        Parsed::OpenAi { variant, version } if version.major == 5 || (version.major == 6 && variant == "astra") => {
            (provider == "openai" && api == "openai-responses") || (provider == "openai-codex" && api == "openai-codex-responses")
        }
        _ => false,
    };
    if patch_type {
        m.insert("applyPatchToolType".into(), Value::from("freeform"));
    } else {
        del(m, "applyPatchToolType");
    }
    if (api == "anthropic-messages" || api == "bedrock-converse-stream") && is_forced_tool_choice_incapable(&id) {
        compat_merge(m, &[("toolChoiceSupport", Value::from("auto"))]);
    }
    if let Parsed::Anthropic { kind, version } = parsed {
        if provider == "anthropic" && kind == "opus" && eq(*version, "4.5") {
            set_cost_field(m, "cacheRead", 0.5);
            set_cost_field(m, "cacheWrite", 6.25);
        }
        if provider == "amazon-bedrock" && kind == "opus" && eq(*version, "4.6") {
            set_cost_field(m, "cacheRead", 0.5);
            set_cost_field(m, "cacheWrite", 6.25);
            m.insert("contextWindow".into(), num(1_000_000.0));
            m.insert("maxTokens".into(), num(128_000.0));
        }
    }
    if let Parsed::OpenAi { variant, version } = parsed {
        apply_openai_catalog_policy(m, variant, *version);
    }
    if provider == "zai" && id == "glm-5.2" {
        m.insert("contextWindow".into(), num(1_000_000.0));
    }
    if provider == "zai" && id == "glm-5.3" {
        m.insert("thinking".into(), glm_thinking());
    }
    if provider == "zai" && id == "glm-5.3-flash" {
        m.insert("contextWindow".into(), num(1_000_000.0));
        m.insert("maxTokens".into(), num(131_072.0));
        m.insert("thinking".into(), glm_thinking());
    }
    if is_groq_compound(m) {
        m.insert("reasoning".into(), Value::Bool(false));
        del(m, "thinking");
    }
    if provider == "kilo" && id == "stealth/ox-alpha" {
        m.insert("reasoning".into(), Value::Bool(true));
        m.insert("input".into(), serde_json::json!(["text", "image"]));
        m.insert("contextWindow".into(), num(1_048_576.0));
        m.insert("maxTokens".into(), num(131_072.0));
        m.insert("thinking".into(), glm_thinking());
    }
    if provider == "alibaba-token-plan" && ALIBABA_DEEPSEEK_V4_PINNED.iter().any(|(i, _)| *i == id) {
        m.insert("contextWindow".into(), num(1_000_000.0));
        m.insert("maxTokens".into(), num(384_000.0));
        compat_merge(m, &[("supportsDeveloperRole", Value::Bool(false)), ("supportsReasoningEffort", Value::Bool(true)), ("reasoningContentField", Value::from("reasoning_content")), ("requiresReasoningContentForToolCalls", Value::Bool(true))]);
    }
    if provider == "alibaba-token-plan" && id == "glm-5.3" {
        m.insert("contextWindow".into(), num(1_000_000.0));
        m.insert("maxTokens".into(), num(131_072.0));
        compat_merge(m, &[("supportsDeveloperRole", Value::Bool(false)), ("supportsReasoningEffort", Value::Bool(true)), ("reasoningContentField", Value::from("reasoning_content")), ("requiresReasoningContentForToolCalls", Value::Bool(true))]);
        m.insert("thinking".into(), glm_thinking());
    }
    if provider == "xai" && (id == "grok-4.5" || id == "grok-4.6") {
        let capped = nf(m, "maxTokens").min(64_000.0);
        m.insert("maxTokens".into(), num(capped));
    }
    if (id == "MiniMax-M3" || id == "MiniMax-M3[1m]") && matches!(provider.as_str(), "minimax" | "minimax-cn" | "minimax-code" | "minimax-code-cn") {
        m.insert("contextWindow".into(), num(1_000_000.0));
    }
    let canonical = id.to_lowercase();
    let canonical = canonical.rsplit('/').next().unwrap_or("");
    let canonical = canonical.strip_suffix(":batch").unwrap_or(canonical);
    if canonical == "gemini-4-argon" {
        let capped = nf(m, "maxTokens").min(65_536.0);
        m.insert("maxTokens".into(), num(capped));
    }
}

/// 원본 `applyOpenAICatalogPolicy`(`applyGpt55ContextWindow`·`applyGpt56ContextWindow` 포함).
fn apply_openai_catalog_policy(m: &mut ModelObj, variant: &str, version: SemVer) {
    if variant == "base" && eq(version, "5.5") {
        if st(m, "provider") == "jetbrains-junie" {
            return;
        }
        let cw = if st(m, "provider") == "openai-codex" || st(m, "api") == "openai-codex-responses" { CODEX_GENERIC_CONTEXT_WINDOW } else { 1_000_000.0 };
        m.insert("contextWindow".into(), num(cw));
        return;
    }
    if is_codex_gpt56_tier(m) && is_codex_product_transport(m) {
        m.insert("contextWindow".into(), num(CODEX_GPT_5_6_ENFORCED));
        return;
    }
    if variant.starts_with("codex") && variant != "codex-spark" {
        m.insert("contextWindow".into(), num(CODEX_GENERIC_CONTEXT_WINDOW));
        return;
    }
    if st(m, "api") == "openai-codex-responses" && eq(version, "5.4") {
        let priority = match variant {
            "base" => Some(0.0),
            "mini" => Some(1.0),
            "nano" => Some(2.0),
            _ => None,
        };
        if let Some(p) = priority {
            m.insert("priority".into(), num(p));
        }
        if variant == "mini" || variant == "nano" {
            m.insert("contextWindow".into(), num(CODEX_GENERIC_CONTEXT_WINDOW));
        }
    }
}

fn non_negative_finite(v: f64) -> f64 {
    if v.is_finite() && v >= 0.0 { v } else { 0.0 }
}

/// 원본 `applyGeneratedModelPolicies`: 각 모델을 `refreshModelThinking`으로 다시 계산한 뒤 정책을 적용한다.
pub fn apply_generated_model_policies(models: &mut [ModelObj]) {
    for slot in models.iter_mut() {
        let mut source = std::mem::take(slot);
        let c = ["input", "output", "cacheRead", "cacheWrite"].map(|k| cost_of(&source, k));
        let n = c.map(non_negative_finite);
        let raw_ok = source.get("cost").is_some_and(|v| ["input", "output", "cacheRead", "cacheWrite"].iter().all(|k| v.get(k).and_then(Value::as_f64).is_some()));
        if !raw_ok || c != n {
            set_cost(&mut source, n[0], n[1], n[2], n[3]);
        }
        let provider = st(&source, "provider").to_string();
        let id = st(&source, "id").to_string();
        if provider == "xai" && (id == "grok-4.5" || id == "grok-4.6") {
            source.insert("reasoning".into(), Value::Bool(true));
        }
        if provider == "alibaba-token-plan"
            && let Some((_, pinned_name)) = ALIBABA_DEEPSEEK_V4_PINNED.iter().find(|(i, _)| *i == id)
        {
            source.insert("reasoning".into(), Value::Bool(true));
            source.insert("name".into(), Value::from(*pinned_name));
        }
        if provider == "alibaba-token-plan" && id == "glm-5.3" {
            source.insert("reasoning".into(), Value::Bool(true));
            source.insert("name".into(), Value::from("GLM-5.3"));
        }
        if id.rsplit('/').next().unwrap_or("").to_lowercase() == "muse-spark-1.2" {
            source.insert("reasoning".into(), Value::Bool(true));
        }
        if provider == "omlx" {
            source.insert("reasoning".into(), Value::Bool(true));
        }
        if provider == "cursor" && matches!(id.as_str(), "kimi-k3-low" | "kimi-k3-high" | "kimi-k3-max") {
            source.insert("contextWindow".into(), num(1_048_576.0));
        }
        let mut model = refresh_model_thinking(source);
        let parsed = parse_known_model(&id);
        apply_generated_model_policy(&mut model, &parsed);
        *slot = model;
    }
}

/// 원본 `applyFinalCodexGpt56ContextCap`(사용자 덮어쓰기 없음).
pub fn apply_final_codex_cap(models: Vec<ModelObj>) -> Vec<ModelObj> {
    models
        .into_iter()
        .map(|mut m| {
            if is_codex_gpt56_tier(&m) && is_codex_product_transport(&m) {
                m.insert("contextWindow".into(), num(CODEX_GPT_5_6_ENFORCED));
            }
            m
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 목록 정리
// ---------------------------------------------------------------------------

/// 원본 `isSafeCatalogModelId`.
pub fn safe_id(v: Option<&Value>) -> Option<&str> {
    let s = v?.as_str()?;
    catalog::is_safe_model_id(s).then_some(s)
}

/// 원본 `passModelList`: 우리가 쓴 출처(번들·캐시 행)용 빠른 길. 필드 검증 없이 안전한 id·퇴역만 거른다.
pub fn pass_model_list(values: &[Value]) -> Vec<ModelObj> {
    let mut out: Vec<ModelObj> = Vec::new();
    for item in values {
        let Some(obj) = item.as_object() else { continue };
        let Some(id) = safe_id(obj.get("id")) else { continue };
        if let Some(p) = obj.get("provider").and_then(Value::as_str)
            && catalog::is_retired(p, id)
        {
            continue;
        }
        let mut model = enrich_model_thinking(obj.clone());
        let name = sanitize_model_display_name(st(&model, "name"), st(&model, "id"));
        model.insert("name".into(), Value::from(name));
        out.push(model);
    }
    apply_generated_model_policies(&mut out);
    apply_final_codex_cap(out)
}

fn finite_positive(v: Option<&Value>) -> bool {
    v.and_then(Value::as_f64).is_some_and(|f| f > 0.0 && f.is_finite())
}

/// 원본 `isModelLike`.
fn is_model_like(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    if safe_id(m.get("id")).is_none() {
        return false;
    }
    for k in ["name", "api", "provider", "baseUrl"] {
        if !m.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            return false;
        }
    }
    if !m.get("reasoning").is_some_and(Value::is_boolean) {
        return false;
    }
    let input_ok = m.get("input").and_then(Value::as_array).is_some_and(|a| !a.is_empty() && a.iter().all(|x| matches!(x.as_str(), Some("text" | "image"))));
    if !input_ok {
        return false;
    }
    let cost_ok = m.get("cost").and_then(Value::as_object).is_some_and(|c| ["input", "output", "cacheRead", "cacheWrite"].iter().all(|k| c.get(*k).and_then(Value::as_f64).is_some_and(f64::is_finite)));
    cost_ok && finite_positive(m.get("contextWindow")) && finite_positive(m.get("maxTokens"))
}

/// 원본 `normalizeModelList`: 외부 출처(models.dev·공급자 응답·캐시 폴백)용. 필드를 검증하고 장기 컨텍스트 요금제를 다시 유도하게 비운다.
pub fn normalize_model_list(values: &[Value]) -> Vec<ModelObj> {
    let mut models: Vec<ModelObj> = Vec::new();
    for item in values {
        if !is_model_like(item) {
            continue;
        }
        let obj = item.as_object().cloned().unwrap_or_default();
        if catalog::is_retired(st(&obj, "provider"), st(&obj, "id")) {
            continue;
        }
        let mut model = enrich_model_thinking(obj);
        // 생성 정책이 요금 구간을 다시 유도하고, openrouter만 자기 디스커버리 값을 쓴다.
        if st(&model, "provider") != "openrouter" {
            undef(&mut model, "longContextPricing");
        }
        let name = sanitize_model_display_name(st(&model, "name"), st(&model, "id"));
        model.insert("name".into(), Value::from(name));
        models.push(model);
    }
    apply_generated_model_policies(&mut models);
    apply_final_codex_cap(models)
}

/// 원본 `getBundledModels(provider)`: 번들 항목을 `enrichModelThinking`·호환 기본값·생성 정책에 한 번 통과시킨다(`models.ts:46-83`).
pub fn bundled_models(provider: &str) -> Vec<ModelObj> {
    let mut out = Vec::new();
    for (key, raw) in catalog::bundled_raw(provider) {
        if catalog::is_retired(provider, key) {
            continue;
        }
        let Some(obj) = raw.as_object().cloned() else { continue };
        let mut model = enrich_model_thinking(obj);
        if st(&model, "id") == "minimax-m3" && st(&model, "name") == "MiniMax M3" {
            model.insert("name".into(), Value::from("MiniMax-M3"));
        }
        let api = st(&model, "api").to_string();
        let has_tool_choice = model.get("compat").and_then(|c| c.get("toolChoiceSupport")).is_some_and(|v| !v.is_null());
        if (api == "anthropic-messages" || api == "bedrock-converse-stream") && is_forced_tool_choice_incapable(st(&model, "id")) && !has_tool_choice {
            compat_merge(&mut model, &[("toolChoiceSupport", Value::from("auto"))]);
            out.push(model);
            continue;
        }
        let mut one = [model];
        apply_generated_model_policies(&mut one);
        let [model] = one;
        out.push(model);
    }
    out
}

/// 모델 객체의 api가 이 구현이 해석하는 전송인가(목록 표현에서 `model`이 있는가).
pub fn api_known(m: &ModelObj) -> bool {
    Api::parse(st(m, "api")).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> ModelObj {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn fable_5_2는_anthropic_messages의_xhigh와_max를_포함한_thinking을_받는다() {
        let m = obj(json!({"id":"claude-fable-5-2","name":"Claude Fable 5.2","api":"anthropic-messages","provider":"anthropic","baseUrl":"https://api.anthropic.com","reasoning":true,"input":["text","image"],"cost":{"input":5,"output":25,"cacheRead":0.5,"cacheWrite":6.25},"contextWindow":1000000,"maxTokens":128000}));
        let out = pass_model_list(&[Value::Object(m)]);
        let t = out[0].get("thinking").unwrap();
        assert_eq!(t.get("mode").and_then(Value::as_str), Some("anthropic-adaptive"));
        assert_eq!((t["minLevel"].as_str(), t["maxLevel"].as_str()), (Some("minimal"), Some("max")));
        // 이름은 정책이 `Claude`를 `Anthropic`으로 바꾼다.
        assert_eq!(out[0]["name"], "Anthropic Fable 5.2");
        // Bedrock Fable 5.2는 xhigh 없이 max까지 지원한다.
        let b = obj(json!({"id":"us.anthropic.claude-fable-5-2","name":"Claude Fable 5.2","api":"bedrock-converse-stream","provider":"amazon-bedrock","baseUrl":"https://bedrock-runtime.us-east-1.amazonaws.com","reasoning":true,"input":["text","image"],"cost":{"input":8,"output":40,"cacheRead":0.8,"cacheWrite":10},"contextWindow":1000000,"maxTokens":128000}));
        let bout = pass_model_list(&[Value::Object(b)]);
        let bt = bout[0].get("thinking").unwrap();
        assert_eq!(bt["mode"].as_str(), Some("anthropic-adaptive"));
        assert_eq!(bt["levels"], json!(["minimal", "low", "medium", "high", "max"]));
    }

    #[test]
    fn gemini_4_carbon과_antigravity_acp_thinking을_처리한다() {
        let carbon = obj(json!({"id":"gemini-4-carbon","name":"Gemini 4 Carbon","api":"google-generative-ai","provider":"google","baseUrl":"https://generativelanguage.googleapis.com/v1beta","reasoning":true,"input":["text","image"],"cost":{"input":2,"output":10,"cacheRead":0.1,"cacheWrite":0},"contextWindow":1048576,"maxTokens":32768}));
        let out = pass_model_list(&[Value::Object(carbon)]);
        let t = out[0].get("thinking").unwrap();
        assert_eq!(t["mode"].as_str(), Some("google-level"));
        assert_eq!((t["minLevel"].as_str(), t["maxLevel"].as_str()), (Some("low"), Some("high")));
        let agy = obj(json!({"id":"gemini-4-neon","name":"Gemini 4 Neon","api":"antigravity-acp","provider":"agy","baseUrl":"acp://agy-cli","reasoning":true,"input":["text"],"thinking":{"mode":"effort","minLevel":"low","maxLevel":"high","levels":["low","high"]},"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":524288,"maxTokens":64000}));
        let refreshed = refresh_model_thinking(agy);
        assert_eq!(refreshed["thinking"]["levels"], json!(["low", "high"]));
    }

    #[test]
    fn 추론이_아닌_모델은_thinking이_빠지고_안전하지_않은_id는_버린다() {
        let m = obj(json!({"id":"a","name":"A","api":"openai-completions","provider":"groq","baseUrl":"https://api.groq.com/openai/v1","reasoning":false,"input":["text"],"thinking":{"mode":"effort","minLevel":"low","maxLevel":"high"},"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":1,"maxTokens":1}));
        let bad = obj(json!({"id":"a\u{7}","name":"A","api":"x","provider":"x"}));
        let out = pass_model_list(&[Value::Object(m), Value::Object(bad)]);
        assert_eq!(out.len(), 1);
        assert!(is_undef(&out[0], "thinking"));
    }

    #[test]
    fn 검증은_입력_배열과_한도를_본다() {
        let good = json!({"id":"a","name":"A","api":"x","provider":"p","baseUrl":"u","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":10,"maxTokens":5});
        assert!(is_model_like(&good));
        let mut bad = good.clone();
        bad["input"] = json!(["pdf"]);
        assert!(!is_model_like(&bad));
        let mut zero = good.clone();
        zero["contextWindow"] = json!(0);
        assert!(!is_model_like(&zero));
    }

    #[test]
    fn 번들_anthropic은_정책을_거쳐도_모델_수가_같다() {
        let out = bundled_models("anthropic");
        assert_eq!(out.len(), catalog::bundled_raw("anthropic").len());
        assert!(out.iter().all(|m| !st(m, "name").contains("Claude")));
    }

    #[test]
    fn semver_표는_원본_사전계산_범위만_해석한다() {
        assert_eq!(parse_semver("4-5").map(|v| (v.major, v.minor)), Some((4, 5)));
        assert_eq!(parse_semver("5").map(|v| (v.major, v.minor)), Some((5, 0)));
        assert!(parse_semver("4-5-20").is_none());
        assert!(parse_semver("10").is_none());
        assert!(parse_semver("4.11").is_none());
    }

    /// 원본이 격리 HOME에서 `--list-models`로 남긴 `models.db`의 `static_fingerprint`(번들 조각의 지문).
    #[test]
    fn 번들_조각의_지문은_원본이_남긴_값과_같다() {
        let fp = |p: &str| {
            let bundled: Vec<Value> = bundled_models(p).into_iter().map(Value::Object).collect();
            crate::model_json::fingerprint_static(&pass_model_list(&bundled))
        };
        assert_eq!(fp("anthropic"), "1ja3uzfuxyz8j");
        assert_eq!(fp("groq"), "2gah9lni5jnok");
        assert_eq!(fp("mistral"), "3cj55zhbbj7v3");
        assert_eq!(fp("openai"), "s1xqyg6e0t2f");
    }
}

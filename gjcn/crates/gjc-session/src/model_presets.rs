//! 수락된 모델 프리셋 레지스트리 읽기(0.20.0 `config/model-preset-registry.ts`).
//!
//! `<agentDir>/model-presets/state.json`(과 `state.backup.json`·`control.json`)에 들어 있는, 서명 검증을 거쳐 수락된 세대를 읽는다.
//! 읽을 때마다 원본처럼 다시 검증한다: 상태 스키마(`parseState`), Ed25519 매니페스트 서명(`verifyManifest`), 정규 JSON 바이트의
//! 크기·sha256 결속(`validateGenerationUncached`), 위험 필드·비밀값·혼동 문자 정책, 보존 출처 사슬(`validateStateGenerations`),
//! 두 사본 복구(`recoverStateCopiesSync`의 읽기 경로 기본값), 폐기 키 복구(`recoverStateForRead`).
//! 어디서든 실패하면 원본처럼 빈 레지스트리와 `error`(`safeError`)를 돌려준다(닫힌 실패).
//!
//! 따르지 않는 것: 원격 갱신(`refreshModelPresetRegistry` — 내려받기·수락·쓰기), 고정·되돌리기·끄기 명령, 실패 진단 파일 쓰기.
//! 같은 두 사본(바이트가 같은 `state.json`·`state.backup.json`)은 한 번만 해석·검증한다(결정적 함수라 결과가 같다).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const CONTRACT_VERSION: &str = "1.0.0";
const MAX_STATE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_HISTORY: usize = 4;
const MAX_RETENTION_ANCESTRY: usize = 64;
const MAX_ERROR_BYTES: usize = 1024;
const SOURCE_REPOSITORY: &str = "https://github.com/Yeachan-Heo/gajae-code";
const RESERVED_IDENTITY_PREFIXES: [&str; 5] = ["gjc-", "gajae-", "system-", "internal-", "__"];
const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
const THINKING_LEVELS: [&str; 8] = ["inherit", "off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// APIs this build can dispatch (#8279). Signed revisions validate `api` as a safe identifier
/// rather than this closed enum, and rows outside this set are projected out only at runtime.
const SUPPORTED_PRESET_APIS: [&str; 13] = [
    "anthropic-messages",
    "antigravity-acp",
    "azure-openai-responses",
    "bedrock-converse-stream",
    "cursor-agent",
    "devin-acp",
    "google-generative-ai",
    "google-vertex",
    "kiro-codewhisperer-stream",
    "ollama-chat",
    "openai-codex-responses",
    "openai-completions",
    "openai-responses",
];

/// 원본 `ModelPresetRegistryTrustedKey`. 공개키는 SPKI에서 꺼낸 Ed25519 원시 32바이트다.
#[derive(Clone, Debug)]
pub struct TrustedKey {
    pub key_id: String,
    pub public_key: [u8; 32],
    pub valid_from: String,
    pub revoked_at: Option<String>,
}

/// 원본 `MODEL_PRESET_REGISTRY_TRUSTED_KEYS`(컴파일된 신뢰 뿌리만).
pub fn builtin_trusted_keys() -> Vec<TrustedKey> {
    let spki = base64_decode("MCowBQYDK2VwAyEAwDhA/c/hX++M+wcBddFEVSm5gB1tVSjKMZPtlMSlTSQ=").unwrap_or_default();
    let mut public_key = [0u8; 32];
    if let Some(tail) = spki.get(12..44) {
        public_key.copy_from_slice(tail);
    }
    vec![TrustedKey { key_id: "registry-root-2026-01".into(), public_key, valid_from: "2026-01-01T00:00:00.000Z".into(), revoked_at: None }]
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// 원본 `AcceptedModelPresetRegistry`. 프로필·프리셋은 스키마를 통과한 원문 JSON이다(보존 항목이 앞).
#[derive(Clone, Debug, Default)]
pub struct Accepted {
    pub profiles: Vec<Value>,
    pub presets: Vec<Value>,
    pub dynamic_providers: Vec<String>,
    pub revision: Option<u64>,
    pub revision_id: Option<String>,
    pub manifest_sha256: Option<String>,
    pub key_id: Option<String>,
    pub source_revision: Option<String>,
    pub retained_profiles: Vec<String>,
    pub retained_presets: Vec<String>,
    pub error: Option<String>,
    pub disabled: bool,
    pub pinned_revision: Option<u64>,
}

// ───────── 정규 JSON(`canonicalModelPresetRegistryJson`) ─────────

/// 원본 `canonicalModelPresetRegistryJson`: 키를 UTF-16 단위 순으로 정렬하고 공백 없이, 숫자는 JS 표기로 쓴다.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_text(n)),
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
    }
}

fn number_text(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return if i.unsigned_abs() <= 9_007_199_254_740_992 { i.to_string() } else { gjc_sdk_state::js::js_number(i as f64) };
    }
    if let Some(u) = n.as_u64() {
        return if u <= 9_007_199_254_740_992 { u.to_string() } else { gjc_sdk_state::js::js_number(u as f64) };
    }
    gjc_sdk_state::js::js_number(n.as_f64().unwrap_or(0.0))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// ───────── 스키마(zod 정의를 손으로 옮김) ─────────

fn compile_re(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

struct Patterns {
    revision: Option<Regex>,
    sha256: Option<Regex>,
    semver: Option<Regex>,
    profile_id: Option<Regex>,
    selector: Option<Regex>,
    safe_text: Option<Regex>,
    promotion_target: Option<Regex>,
    signature: Option<Regex>,
    descriptor_path: Option<Regex>,
    source_revision: Option<Regex>,
    source_path: Option<Regex>,
    generated_by: Option<Regex>,
    key_id: Option<Regex>,
    datetime: Option<Regex>,
    parse_time: Option<Regex>,
    unsafe_url: Option<Regex>,
    secret: Option<Regex>,
    unsafe_key: Option<Regex>,
    marks: Option<Regex>,
    safe_error_prefix: Option<Regex>,
    safe_error_url: Option<Regex>,
    safe_error_secret: Option<Regex>,
    safe_error_ctrl: Option<Regex>,
    env_truthy: Option<Regex>,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        revision: compile_re(r"^[0-9]{8}$"),
        sha256: compile_re(r"^[a-f0-9]{64}$"),
        semver: compile_re(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$"),
        profile_id: compile_re(r"^[a-z0-9][a-z0-9._-]*$"),
        selector: compile_re(r"^[^\s\p{Cc}\p{Cf}]+$"),
        safe_text: compile_re(r"^[^\p{Cc}\p{Cf}]+$"),
        promotion_target: compile_re(r"^[a-z0-9][a-z0-9._-]*/[^\s\p{Cc}\p{Cf}]+$"),
        signature: compile_re(r"^[A-Za-z0-9+/]{86}==$"),
        descriptor_path: compile_re(r"^revisions/[0-9]{8}/[a-z]+\.json$"),
        source_revision: compile_re(r"^[a-f0-9]{40}$"),
        source_path: compile_re(r"^[A-Za-z0-9._/-]+$"),
        generated_by: compile_re(r"^[A-Za-z0-9._/@-]+$"),
        key_id: compile_re(r"^[a-z0-9][a-z0-9._-]+$"),
        // zod v4 `datetime({ offset: false })`: 날짜 검증 + 초·소수 초는 선택, 끝은 `Z`.
        datetime: compile_re(concat!(
            r"^(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))",
            r"T(?:(?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d(?:\.\d+)?)?(?:Z))$"
        )),
        parse_time: compile_re(r"^(\d{4})-(\d{2})-(\d{2})(?:T(\d{2}):(\d{2})(?::(\d{2})(?:\.(\d+))?)?(Z|[+-]\d{2}:\d{2})?)?$"),
        unsafe_url: compile_re(r"(?i)https?://"),
        secret: compile_re(r"(?i)(?:^|[^a-z])(sk-[A-Za-z0-9_-]{12,}|gh[opusr]_[A-Za-z0-9]{12,}|AKIA[0-9A-Z]{16}|Bearer\s+\S+)"),
        unsafe_key: compile_re(r"(?i)^(?:headers?|api[_-]?key|base[_-]?url|secret|password|command|script|extraBody)$"),
        marks: compile_re(r"\p{M}"),
        safe_error_prefix: compile_re(r"^(?:Registry|Cached registry|Cannot pin|Cannot rollback|The preset registry)"),
        safe_error_url: compile_re(r"(?i)https?://[^\s]+"),
        safe_error_secret: compile_re(r"(?i)(api[_-]?key|token|secret|authorization|cookie)\s*[:=]\s*[^\s,;]+"),
        safe_error_ctrl: compile_re(r"[\p{Cc}\p{Cf}]+"),
        env_truthy: compile_re(r"(?i)^(?:1|true|yes|on)$"),
    })
}

fn re_matches(re: &Option<Regex>, s: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(s))
}

/// JS 문자열 길이(UTF-16 단위).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn string_in(v: &Value, min: usize, max: usize, pattern: Option<&Option<Regex>>) -> bool {
    v.as_str().is_some_and(|s| {
        // UTF-16 길이는 문자 수 이상·바이트 수 이하다. ASCII면 셋이 같아 세지 않는다.
        let n = if s.is_ascii() { s.len() } else { js_len(s) };
        n >= min && n <= max && pattern.is_none_or(|p| re_matches(p, s))
    })
}

/// `Number.isSafeInteger`.
fn safe_int(v: &Value) -> Option<i64> {
    let n = v.as_f64()?;
    (n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).then_some(n as i64)
}

fn int_in(v: &Value, min: i64, max: i64) -> bool {
    safe_int(v).is_some_and(|n| n >= min && n <= max)
}

fn nonneg_finite(v: &Value) -> bool {
    v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0)
}

/// 엄격한 객체: 모르는 키가 없고 필수 키가 모두 있다. 값 검사는 `check`가 한다(선택 키는 있을 때만 부른다).
fn strict(v: &Value, required: &[&str], optional: &[&str], check: impl Fn(&str, &Value) -> bool) -> bool {
    let Some(map) = v.as_object() else { return false };
    if map.keys().any(|k| !required.contains(&k.as_str()) && !optional.contains(&k.as_str())) {
        return false;
    }
    required.iter().all(|k| map.contains_key(*k)) && map.iter().all(|(k, x)| check(k, x))
}

fn unique_strings(items: &[Value]) -> bool {
    let mut seen = HashSet::new();
    items.iter().all(|x| x.as_str().is_some_and(|s| seen.insert(s)))
}

fn string_array(v: &Value, min: usize, max: usize, item: impl Fn(&Value) -> bool, unique: bool) -> bool {
    v.as_array().is_some_and(|a| a.len() >= min && a.len() <= max && a.iter().all(&item) && (!unique || unique_strings(a)))
}

fn utc_timestamp(v: &Value) -> bool {
    v.as_str().is_some_and(|s| re_matches(&patterns().datetime, s) && s.ends_with('Z'))
}

fn descriptor(v: &Value) -> bool {
    let p = patterns();
    strict(v, &["path", "sha256", "bytes", "count"], &[], |k, x| match k {
        "path" => string_in(x, 0, 128, Some(&p.descriptor_path)),
        "sha256" => string_in(x, 0, usize::MAX, Some(&p.sha256)),
        "bytes" => int_in(x, 1, 16 * 1024 * 1024),
        _ => int_in(x, 0, 100_000),
    })
}

fn semver(v: &Value) -> bool {
    string_in(v, 0, 32, Some(&patterns().semver))
}

fn compatibility(v: &Value) -> bool {
    strict(v, &["consumerContract"], &[], |_, x| strict(x, &["minVersion", "maxVersion"], &[], |_, y| semver(y)))
}

fn provenance(v: &Value) -> bool {
    let p = patterns();
    strict(v, &["sourceRepository", "sourceRevision", "sourcePaths", "generatedBy", "generatedAt"], &[], |k, x| match k {
        "sourceRepository" => x.as_str() == Some(SOURCE_REPOSITORY),
        "sourceRevision" => string_in(x, 0, usize::MAX, Some(&p.source_revision)),
        "sourcePaths" => string_array(x, 1, 8, |s| string_in(s, 0, 256, Some(&p.source_path)), true),
        "generatedBy" => string_in(x, 0, 128, Some(&p.generated_by)),
        _ => utc_timestamp(x),
    })
}

fn contents(v: &Value) -> bool {
    strict(v, &["presets", "profiles"], &[], |_, x| descriptor(x))
}

fn registry_revision(v: &Value) -> bool {
    int_in(v, 1, 99_999_999)
}

/// 원본 `isCanonicalEd25519SignatureBase64`.
fn canonical_signature(value: &str) -> bool {
    use base64::Engine;
    re_matches(&patterns().signature, value)
        && base64_decode(value).is_some_and(|d| d.len() == 64 && base64::engine::general_purpose::STANDARD.encode(&d) == value)
}

/// 원본 `ModelPresetRegistryManifestSchema`.
pub fn manifest_schema(v: &Value) -> bool {
    let p = patterns();
    strict(v, &["schemaVersion", "signed", "signature"], &[], |k, x| match k {
        "schemaVersion" => x.as_str() == Some("1.0.0"),
        "signed" => strict(x, &["registryRevision", "revision", "publishedAt", "compatibility", "snapshot", "contents", "provenance"], &[], |k, y| match k {
            "registryRevision" => registry_revision(y),
            "revision" => string_in(y, 0, usize::MAX, Some(&p.revision)),
            "publishedAt" => utc_timestamp(y),
            "compatibility" => compatibility(y),
            "snapshot" => descriptor(y),
            "contents" => contents(y),
            _ => provenance(y),
        }),
        _ => strict(x, &["algorithm", "keyId", "value"], &[], |k, y| match k {
            "algorithm" => y.as_str() == Some("Ed25519"),
            "keyId" => string_in(y, 3, 64, Some(&p.key_id)),
            _ => y.as_str().is_some_and(canonical_signature),
        }),
    })
}

/// 원본 `ModelPresetRegistrySnapshotSchema`.
pub fn snapshot_schema(v: &Value) -> bool {
    strict(v, &["schemaVersion", "registryRevision", "revision", "compatibility", "provenance", "contents"], &[], |k, x| match k {
        "schemaVersion" => x.as_str() == Some("1.0.0"),
        "registryRevision" => registry_revision(x),
        "revision" => string_in(x, 0, usize::MAX, Some(&patterns().revision)),
        "compatibility" => compatibility(x),
        "provenance" => provenance(x),
        _ => contents(x),
    })
}

fn selector_value(v: &Value) -> bool {
    let item = |s: &Value| string_in(s, 1, 256, Some(&patterns().selector));
    item(v) || string_array(v, 1, 8, item, true)
}

fn provider_id(v: &Value) -> bool {
    string_in(v, 1, 128, Some(&patterns().profile_id))
}

/// 원본 `RegistryProfileSchema`.
fn profile_schema(v: &Value) -> bool {
    let p = patterns();
    strict(v, &["id", "displayName", "providerGroup", "requiredProviders", "roleBindings"], &["alternativeProviderGroups"], |k, x| match k {
        "id" => string_in(x, 1, 128, Some(&p.profile_id)),
        "displayName" | "providerGroup" => string_in(x, 1, 160, Some(&p.safe_text)),
        "requiredProviders" => string_array(x, 0, 32, provider_id, true),
        "alternativeProviderGroups" => x.as_array().is_some_and(|groups| groups.len() <= 16 && groups.iter().all(|g| string_array(g, 2, 16, provider_id, true))),
        _ => strict(x, &["default"], &["executor", "architect", "planner", "critic"], |_, y| selector_value(y)),
    })
}

/// 원본 `ModelPresetRegistryProfilesSchema`(중복 id 거절 포함).
pub fn profiles_schema(v: &Value) -> bool {
    let ok = strict(v, &["schemaVersion", "revision", "dynamicProviders", "profiles"], &[], |k, x| match k {
        "schemaVersion" => x.as_str() == Some("1.0.0"),
        "revision" => string_in(x, 0, usize::MAX, Some(&patterns().revision)),
        "dynamicProviders" => string_array(x, 0, 128, provider_id, true),
        _ => x.as_array().is_some_and(|a| a.len() <= 4096 && a.iter().all(profile_schema)),
    });
    ok && {
        let mut seen = HashSet::new();
        v["profiles"].as_array().into_iter().flatten().all(|p| seen.insert(p["id"].as_str().unwrap_or_default().to_string()))
    }
}

fn effort(v: &Value) -> bool {
    v.as_str().is_some_and(|s| EFFORTS.contains(&s))
}

fn cost(v: &Value) -> bool {
    strict(v, &["input", "output", "cacheRead", "cacheWrite"], &[], |_, x| nonneg_finite(x))
}

fn compat(v: &Value) -> bool {
    const FLAGS: [&str; 8] = [
        "requiresAssistantContentForToolCalls",
        "requiresReasoningContentForToolCalls",
        "supportsDeveloperRole",
        "supportsMultipleSystemMessages",
        "supportsReasoningEffort",
        "supportsStore",
        "supportsToolChoice",
        "supportsUsageInStreaming",
    ];
    let optional: Vec<&str> = ["maxTokensField", "reasoningContentField", "thinkingFormat", "reasoningEffortMap"].into_iter().chain(FLAGS).collect();
    strict(v, &[], &optional, |k, x| match k {
        "maxTokensField" => x.as_str() == Some("max_tokens"),
        "reasoningContentField" => x.as_str() == Some("reasoning_content"),
        "thinkingFormat" => x.as_str() == Some("zai"),
        "reasoningEffortMap" => strict(x, &[], &EFFORTS, |_, y| effort(y)) && x.as_object().is_some_and(|m| !m.is_empty()),
        _ => x.is_boolean(),
    })
}

/// 원본 `ThinkingSchema`(`superRefine` 규칙 포함).
fn thinking(v: &Value) -> bool {
    let shape = strict(v, &["mode"], &["minLevel", "maxLevel", "defaultLevel", "levels"], |k, x| match k {
        "mode" => x.as_str().is_some_and(|m| ["anthropic-adaptive", "anthropic-budget-effort", "budget", "effort", "google-level"].contains(&m)),
        "levels" => string_array(x, 1, 6, effort, true),
        _ => effort(x),
    });
    if !shape {
        return false;
    }
    let rank = |s: &str| EFFORTS.iter().position(|e| *e == s).unwrap_or(0);
    let level = |k: &str| v.get(k).and_then(Value::as_str);
    let (Some(min), Some(max)) = (level("minLevel"), level("maxLevel")) else { return false };
    if rank(min) > rank(max) {
        return false;
    }
    let levels: Option<Vec<&str>> = v.get("levels").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect());
    if let Some(levels) = &levels
        && (!levels.contains(&min) || !levels.contains(&max) || levels.iter().any(|l| rank(l) < rank(min) || rank(l) > rank(max)))
    {
        return false;
    }
    match level("defaultLevel") {
        Some(d) => match &levels {
            Some(levels) => levels.contains(&d),
            None => rank(d) >= rank(min) && rank(d) <= rank(max),
        },
        None => true,
    }
}

/// 원본 `RegistryPresetSchema`.
fn preset_schema(v: &Value) -> bool {
    let p = patterns();
    let modalities = |x: &Value| string_array(x, 1, 2, |m| m.as_str().is_some_and(|s| s == "text" || s == "image"), true);
    strict(
        v,
        &["id", "provider", "name", "api", "reasoning", "input", "cost", "contextWindow", "maxTokens"],
        &["output", "compat", "thinking", "longContextPricing", "applyPatchToolType", "preferWebsockets", "premiumMultiplier", "priority", "contextPromotionTarget"],
        |k, x| match k {
            "id" => string_in(x, 1, 192, Some(&p.selector)),
            "provider" => string_in(x, 1, 192, Some(&p.profile_id)),
            "name" => string_in(x, 1, 256, Some(&p.safe_text)),
            "api" => string_in(x, 1, 128, Some(&p.profile_id)),
            "reasoning" | "preferWebsockets" => x.is_boolean(),
            "input" | "output" => modalities(x),
            "cost" => cost(x),
            "contextWindow" | "maxTokens" => int_in(x, 1, i64::MAX),
            "compat" => compat(x),
            "thinking" => thinking(x),
            "longContextPricing" => strict(x, &["threshold", "cost"], &[], |k, y| if k == "threshold" { int_in(y, 1, i64::MAX) } else { cost(y) }),
            "applyPatchToolType" => x.as_str() == Some("freeform"),
            "premiumMultiplier" => nonneg_finite(x),
            "priority" => int_in(x, 0, i64::MAX),
            _ => string_in(x, 3, 256, Some(&p.promotion_target)),
        },
    )
}

fn preset_key(v: &Value) -> String {
    format!("{}\u{0}{}", v["provider"].as_str().unwrap_or_default(), v["id"].as_str().unwrap_or_default())
}

/// 원본 `ModelPresetRegistryPresetsSchema`(provider/id 중복 거절 포함).
pub fn presets_schema(v: &Value) -> bool {
    let ok = strict(v, &["schemaVersion", "revision", "presets"], &[], |k, x| match k {
        "schemaVersion" => x.as_str() == Some("1.0.0"),
        "revision" => string_in(x, 0, usize::MAX, Some(&patterns().revision)),
        _ => x.as_array().is_some_and(|a| a.len() <= 100_000 && a.iter().all(preset_schema)),
    });
    ok && {
        let mut seen = HashSet::new();
        v["presets"].as_array().into_iter().flatten().all(|p| seen.insert(preset_key(p)))
    }
}

// ───────── 문서 안전 정책 ─────────

fn fail<T>(message: impl Into<String>) -> Result<T, String> {
    Err(message.into())
}

/// 원본 `assertSafeRegistryDocument`.
fn assert_safe_document(value: &Value, location: &str) -> Result<(), String> {
    let p = patterns();
    match value {
        Value::String(s) => {
            if re_matches(&p.unsafe_url, s) && s != SOURCE_REPOSITORY {
                return fail(format!("Registry document contains an unsafe URL at {location}."));
            }
            if re_matches(&p.secret, s) {
                return fail(format!("Registry document contains possible secret material at {location}."));
            }
            Ok(())
        }
        Value::Array(items) => items.iter().enumerate().try_for_each(|(i, x)| assert_safe_document(x, &format!("{location}[{i}]"))),
        Value::Object(map) => map.iter().try_for_each(|(k, x)| {
            if re_matches(&p.unsafe_key, k) {
                return fail(format!("Registry document contains unsafe field {location}.{k}."));
            }
            assert_safe_document(x, &format!("{location}.{k}"))
        }),
        _ => Ok(()),
    }
}

fn homoglyph(c: char) -> Option<char> {
    Some(match c {
        'а' | 'Α' | 'α' => 'a',
        'е' | 'Ε' | 'ε' => 'e',
        'о' | 'Ο' | 'ο' => 'o',
        'р' | 'Ρ' | 'ρ' => 'p',
        'с' => 'c',
        'х' | 'Χ' | 'χ' => 'x',
        'у' | 'Υ' | 'υ' => 'y',
        'і' | 'Ι' | 'ι' => 'i',
        'ј' => 'j',
        'к' | 'Κ' | 'κ' => 'k',
        'м' | 'Μ' => 'm',
        'т' | 'Τ' | 'τ' => 't',
        'в' | 'Β' | 'β' => 'b',
        'н' | 'Η' => 'h',
        'Ζ' => 'z',
        'Ν' => 'n',
        'ν' => 'v',
        _ => return None,
    })
}

/// 원본 `identitySkeleton`: NFKD → 결합 표지 제거 → 소문자 → 혼동 문자 접기.
fn identity_skeleton(value: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let decomposed: String = value.nfkd().collect();
    let stripped = match &patterns().marks {
        Some(re) => re.replace_all(&decomposed, "").to_lowercase(),
        None => decomposed.to_lowercase(),
    };
    stripped.chars().map(|c| homoglyph(c).unwrap_or(c)).collect()
}

/// 원본 `assertUniqueRegistryNames`.
fn assert_unique_names(values: &[String], label: &str) -> Result<(), String> {
    let mut exact = HashSet::new();
    let mut folded: HashMap<String, &str> = HashMap::new();
    for value in values {
        if !exact.insert(value.as_str()) {
            return fail(format!("Registry document contains duplicate {label}."));
        }
        let skeleton = identity_skeleton(value);
        if folded.get(&skeleton).is_some_and(|previous| *previous != value) {
            return fail(format!("Registry document contains confusable {label}."));
        }
        folded.insert(skeleton, value);
        let lower = value.to_lowercase();
        if RESERVED_IDENTITY_PREFIXES.iter().any(|p| lower.starts_with(p)) {
            return fail(format!("Registry document uses a reserved {label} namespace."));
        }
    }
    Ok(())
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// 원본 `assertRegistryIdentityPolicy`(프로필 id·동적 공급자·프리셋 선택자).
fn assert_identity_policy(profiles: Option<&[Value]>, dynamic: Option<&[Value]>, presets: Option<&[Value]>) -> Result<(), String> {
    if let Some(profiles) = profiles {
        let ids: Vec<String> = profiles.iter().map(|p| p.get("id").map(js_string).unwrap_or_default()).collect();
        assert_unique_names(&ids, "profile id")?;
    }
    if let Some(dynamic) = dynamic {
        assert_unique_names(&dynamic.iter().map(js_string).collect::<Vec<_>>(), "dynamic provider id")?;
    }
    if let Some(presets) = presets {
        let selectors: Vec<String> = presets
            .iter()
            .map(|p| format!("{}/{}", p.get("provider").map(js_string).unwrap_or_default(), p.get("id").map(js_string).unwrap_or_default()))
            .collect();
        assert_unique_names(&selectors, "preset selector")?;
    }
    Ok(())
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

// ───────── 매니페스트·세대 검증 ─────────

fn compare_semver(left: &str, right: &str) -> i64 {
    let a: Vec<i64> = left.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let b: Vec<i64> = right.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    for i in 0..3 {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x - y;
        }
    }
    0
}

/// ISO 시각(`Date.parse`가 받는 `YYYY-MM-DDTHH:MM[:SS[.f]](Z|±HH:MM)` 꼴)을 밀리초로.
fn parse_time_ms(text: &str) -> Option<i64> {
    let caps = patterns().parse_time.as_ref()?.captures(text)?;
    let n = |i: usize| caps.get(i).map_or(Some(0), |m| m.as_str().parse::<i64>().ok());
    let date = chrono::NaiveDate::from_ymd_opt(n(1)? as i32, n(2)? as u32, n(3)? as u32)?;
    let time = chrono::NaiveTime::from_hms_opt(n(4)? as u32, n(5)? as u32, n(6)? as u32)?;
    let fraction = caps.get(7).map_or(0, |m| {
        let digits: String = m.as_str().chars().chain(std::iter::repeat('0')).take(3).collect();
        digits.parse::<i64>().unwrap_or(0)
    });
    let mut ms = date.and_time(time).and_utc().timestamp_millis() + fraction;
    if let Some(zone) = caps.get(8).map(|m| m.as_str()).filter(|z| *z != "Z") {
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let hours = zone.get(1..3)?.parse::<i64>().ok()?;
        let mins = zone.get(4..6)?.parse::<i64>().ok()?;
        let minutes = hours * 60 + mins;
        ms -= sign * minutes * 60_000;
    }
    Some(ms)
}

/// 원본 `assertCompatible`.
fn assert_compatible(compatibility: &Value) -> Result<(), String> {
    let range = &compatibility["consumerContract"];
    let (min, max) = (range["minVersion"].as_str().unwrap_or_default(), range["maxVersion"].as_str().unwrap_or_default());
    if compare_semver(min, max) > 0 {
        return fail("Registry compatibility bounds are inverted.");
    }
    if compare_semver(CONTRACT_VERSION, min) < 0 || compare_semver(CONTRACT_VERSION, max) > 0 {
        return fail("Registry manifest is incompatible with this GJC preset contract.");
    }
    Ok(())
}

/// 원본 `verifyManifest`.
fn verify_manifest(manifest: &Value, keys: &[TrustedKey], allow_revoked: bool) -> Result<(), String> {
    let signed = &manifest["signed"];
    assert_compatible(&signed["compatibility"])?;
    let revision = signed["registryRevision"].as_u64().unwrap_or(0);
    if signed["revision"].as_str() != Some(format!("{revision:08}").as_str()) {
        return fail("Registry revision identity is inconsistent.");
    }
    let key_id = manifest["signature"]["keyId"].as_str().unwrap_or_default();
    let Some(key) = keys.iter().find(|k| k.key_id == key_id) else { return fail(format!("Registry signature key id is not trusted: {key_id}.")) };
    let published = signed["publishedAt"].as_str().and_then(parse_time_ms);
    match (published, parse_time_ms(&key.valid_from)) {
        (Some(p), Some(from)) if p >= from => {}
        _ => return fail("Registry manifest predates its signing key validity."),
    }
    if key.revoked_at.is_some() && !allow_revoked {
        return fail("Registry manifest signing key is revoked.");
    }
    let signature_text = manifest["signature"]["value"].as_str().unwrap_or_default();
    if !canonical_signature(signature_text) {
        return fail("Registry signature encoding is not canonical.");
    }
    let signature = base64_decode(signature_text).unwrap_or_default();
    let public = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key.public_key);
    if public.verify(canonical_json(signed).as_bytes(), &signature).is_err() {
        return fail("Registry manifest signature verification failed.");
    }
    Ok(())
}

/// 원본 `assertManifestBindings`.
fn assert_manifest_bindings(manifest: &Value) -> Result<(), String> {
    let signed = &manifest["signed"];
    let prefix = format!("revisions/{}/", signed["revision"].as_str().unwrap_or_default());
    for descriptor in [&signed["snapshot"], &signed["contents"]["profiles"], &signed["contents"]["presets"]] {
        if !descriptor["path"].as_str().is_some_and(|p| p.starts_with(&prefix)) {
            return fail("Registry descriptor path does not match its revision.");
        }
    }
    Ok(())
}

fn assert_content_descriptor(bytes: &[u8], descriptor: &Value, description: &str) -> Result<(), String> {
    if descriptor["bytes"].as_u64() != Some(bytes.len() as u64) {
        return fail(format!("{description} size mismatch."));
    }
    if descriptor["sha256"].as_str() != Some(sha256_hex(bytes).as_str()) {
        return fail(format!("{description} digest mismatch."));
    }
    Ok(())
}

/// 원본 `splitSelectorThinkingSuffix`를 거친 `selectorIdentityCandidates`.
fn selector_identities(selector: &str) -> Vec<String> {
    match selector.rfind(':') {
        Some(i) if THINKING_LEVELS.contains(&&selector[i + 1..]) => vec![selector.to_string(), selector[..i].to_string()],
        _ => vec![selector.to_string()],
    }
}

fn binding_selectors(profile: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for binding in profile["roleBindings"].as_object().into_iter().flat_map(|m| m.values()) {
        match binding {
            Value::String(s) => out.push(s.clone()),
            Value::Array(items) => out.extend(items.iter().filter_map(Value::as_str).map(str::to_string)),
            _ => {}
        }
    }
    out
}

/// 원본 `presetReferenceIndex`·`selectorReferencesPreset`(#8279): 서명 검증과 런타임 투영이 같은 색인을 공유한다.
struct PresetReferenceIndex<'a> {
    exact: HashSet<String>,
    bare: HashSet<&'a str>,
    dynamic: HashSet<&'a str>,
}

impl<'a> PresetReferenceIndex<'a> {
    fn build(presets: &'a [Value], dynamic_providers: impl IntoIterator<Item = &'a str>) -> Self {
        let exact = presets
            .iter()
            .map(|p| format!("{}/{}", p["provider"].as_str().unwrap_or_default(), p["id"].as_str().unwrap_or_default()))
            .collect();
        let bare = presets.iter().filter_map(|p| p["id"].as_str()).collect();
        let dynamic = dynamic_providers.into_iter().collect();
        Self { exact, bare, dynamic }
    }

    fn matches(&self, selector: &str) -> bool {
        selector_identities(selector).iter().any(|identity| {
            if self.exact.contains(identity) || self.bare.contains(identity.as_str()) {
                return true;
            }
            identity.find('/').is_some_and(|slash| self.dynamic.contains(&identity[..slash]))
        })
    }
}

/// 원본 `assertProfilePresetReferences`.
fn assert_profile_preset_references(profiles: &[Value], dynamic: &[Value], presets: &[Value]) -> Result<(), String> {
    let index = PresetReferenceIndex::build(presets, dynamic.iter().filter_map(Value::as_str));
    for profile in profiles {
        for selector in binding_selectors(profile) {
            if !index.matches(&selector) {
                return fail(format!("Registry profile {} references an unknown model alias.", profile["id"].as_str().unwrap_or_default()));
            }
        }
    }
    Ok(())
}

/// 원본 `generationPresets`(#8279): 이 빌드가 전송할 수 있는 API의 프리셋만 런타임에 투영한다.
fn generation_presets(g: &Generation) -> Vec<Value> {
    g.retained_presets
        .iter()
        .chain(arr(&g.presets["presets"]))
        .filter(|preset| preset["api"].as_str().is_some_and(|api| SUPPORTED_PRESET_APIS.contains(&api)))
        .cloned()
        .collect()
}

/// 원본 `generationProfiles`(#8279): 투영된 프리셋·동적 공급자를 가리키는 역할 바인딩이 모든 역할에 있는 프로필만 남긴다.
fn generation_profiles(g: &Generation, presets: &[Value]) -> Vec<Value> {
    let dynamic = g
        .retained_dynamic_providers
        .iter()
        .map(String::as_str)
        .chain(arr(&g.profiles["dynamicProviders"]).iter().filter_map(Value::as_str));
    let index = PresetReferenceIndex::build(presets, dynamic);
    g.retained_profiles
        .iter()
        .chain(arr(&g.profiles["profiles"]))
        .filter(|profile| {
            profile["roleBindings"].as_object().is_some_and(|bindings| {
                bindings.values().all(|binding| match binding {
                    Value::String(s) => index.matches(s),
                    Value::Array(items) => items.iter().filter_map(Value::as_str).any(|s| index.matches(s)),
                    _ => false,
                })
            })
        })
        .cloned()
        .collect()
}

// ───────── 수락된 세대와 상태 ─────────

/// 원본 `AcceptedGeneration`.
#[derive(Clone, Debug)]
struct Generation {
    manifest: Value,
    snapshot: Value,
    profiles: Value,
    presets: Value,
    manifest_sha256: String,
    retained_profiles: Vec<Value>,
    retained_presets: Vec<Value>,
    retained_dynamic_providers: Vec<String>,
    retained_from_revision: Option<u64>,
    revoked: bool,
    accepted_at: String,
    etag: Option<String>,
    manifest_url: Option<String>,
    manifest_origin: Option<String>,
}

impl Generation {
    fn revision(&self) -> u64 {
        self.manifest["signed"]["registryRevision"].as_u64().unwrap_or(0)
    }
    fn key_id(&self) -> &str {
        self.manifest["signature"]["keyId"].as_str().unwrap_or_default()
    }
}

/// 원본 `RegistryState`(읽기에 쓰는 칸만).
#[derive(Clone, Debug, Default)]
struct State {
    active_revision: Option<u64>,
    highest_seen_revision: Option<u64>,
    highest_seen_manifest_sha256: Option<String>,
    history: Vec<Arc<Generation>>,
    last_checked_at: Option<String>,
    /// 읽을 때 `safeError`로 다듬은 값.
    last_error: Option<String>,
    /// 쓸 때의 칸 차례와 모르는 칸(원본은 읽은 객체를 펼쳐 `{...state, …}`로 다시 쓴다). 값이 `None`인 칸은 `undefined` 자리다.
    raw: Vec<(String, Option<Value>)>,
}

/// 한 번의 읽기 안에서 같은 세대(같은 `Arc`)의 검증 결과를 기억한다(원본 `generationValidationCache`).
struct Verifier<'a> {
    keys: &'a [TrustedKey],
    memo: Mutex<HashMap<(usize, bool), Result<(), String>>>,
}

impl Verifier<'_> {
    /// 여러 세대의 기본 검증(`allowRevoked=false`)을 미리 나란히 돌려 메모를 채운다. 결과는 차례대로 부를 때와 같다.
    fn warm(&self, generations: &[Arc<Generation>]) {
        std::thread::scope(|scope| {
            for g in generations {
                scope.spawn(move || {
                    let _ = self.validate(g, false);
                });
            }
        });
    }

    fn validate(&self, generation: &Arc<Generation>, allow_revoked: bool) -> Result<(), String> {
        let key = (Arc::as_ptr(generation) as usize, allow_revoked);
        if let Some(found) = self.memo.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            return found.clone();
        }
        let outcome = validate_generation_uncached(generation, self.keys, allow_revoked);
        self.memo.lock().unwrap_or_else(|p| p.into_inner()).insert(key, outcome.clone());
        outcome
    }
}

/// 원본 `validateGenerationUncached`.
fn validate_generation_uncached(g: &Generation, keys: &[TrustedKey], allow_revoked: bool) -> Result<(), String> {
    let manifest = &g.manifest;
    let signed = &manifest["signed"];
    assert_safe_document(manifest, "$")?;
    verify_manifest(manifest, keys, allow_revoked)?;
    assert_manifest_bindings(manifest)?;
    assert_content_descriptor(canonical_json(&g.snapshot).as_bytes(), &signed["snapshot"], "Cached registry snapshot")?;
    assert_safe_document(&g.snapshot, "$")?;
    let same = |a: &Value, b: &Value| canonical_json(a) == canonical_json(b);
    if g.snapshot["registryRevision"] != signed["registryRevision"]
        || g.snapshot["revision"] != signed["revision"]
        || !same(&g.snapshot["compatibility"], &signed["compatibility"])
        || !same(&g.snapshot["provenance"], &signed["provenance"])
        || !same(&g.snapshot["contents"], &signed["contents"])
    {
        return fail("Registry snapshot does not match the signed manifest.");
    }
    let contents = &signed["contents"];
    assert_content_descriptor(canonical_json(&g.profiles).as_bytes(), &contents["profiles"], "Cached registry profiles")?;
    assert_safe_document(&g.profiles, "$")?;
    assert_identity_policy(Some(arr(&g.profiles["profiles"])), Some(arr(&g.profiles["dynamicProviders"])), None)?;
    if g.profiles["revision"] != signed["revision"] || arr(&g.profiles["profiles"]).len() as u64 != contents["profiles"]["count"].as_u64().unwrap_or(u64::MAX) {
        return fail("Cached registry profile identity is invalid.");
    }
    assert_content_descriptor(canonical_json(&g.presets).as_bytes(), &contents["presets"], "Cached registry presets")?;
    assert_safe_document(&g.presets, "$")?;
    assert_identity_policy(None, None, Some(arr(&g.presets["presets"])))?;
    if g.presets["revision"] != signed["revision"] || arr(&g.presets["presets"]).len() as u64 != contents["presets"]["count"].as_u64().unwrap_or(u64::MAX) {
        return fail("Cached registry preset identity is invalid.");
    }
    assert_profile_preset_references(arr(&g.profiles["profiles"]), arr(&g.profiles["dynamicProviders"]), arr(&g.presets["presets"]))?;
    if sha256_hex(canonical_json(manifest).as_bytes()) != g.manifest_sha256 {
        return fail("Cached registry manifest digest is invalid.");
    }
    for retained in [Value::Array(g.retained_profiles.clone()), Value::Array(g.retained_presets.clone())] {
        assert_safe_document(&retained, "$")?;
    }
    assert_safe_document(&Value::from(g.retained_dynamic_providers.clone()), "$")?;
    // 보존 항목이 없으면 합친 문서는 위에서 검사한 문서와 같아 같은 검사를 되풀이하지 않는다.
    if g.retained_profiles.is_empty() && g.retained_presets.is_empty() && g.retained_dynamic_providers.is_empty() {
        return Ok(());
    }
    let dynamic: Vec<Value> = g.retained_dynamic_providers.iter().map(|s| Value::String(s.clone())).chain(arr(&g.profiles["dynamicProviders"]).iter().cloned()).collect();
    let profiles: Vec<Value> = g.retained_profiles.iter().chain(arr(&g.profiles["profiles"])).cloned().collect();
    let presets: Vec<Value> = g.retained_presets.iter().chain(arr(&g.presets["presets"])).cloned().collect();
    assert_identity_policy(Some(&profiles), Some(&dynamic), None)?;
    assert_identity_policy(None, None, Some(&presets))?;
    assert_profile_preset_references(&profiles, &dynamic, &presets)
}

/// 원본 `safeError`.
fn safe_error(raw: &str) -> String {
    let p = patterns();
    if !re_matches(&p.safe_error_prefix, raw) {
        return "Registry refresh failed.".into();
    }
    let redacted = match &p.safe_error_url {
        Some(re) => re.replace_all(raw, "<registry-url>").into_owned(),
        None => raw.to_string(),
    };
    let redacted = match &p.safe_error_secret {
        Some(re) => re.replace_all(&redacted, "$1=<redacted>").into_owned(),
        None => redacted,
    };
    let redacted = match &p.safe_error_ctrl {
        Some(re) => re.replace_all(&redacted, " ").into_owned(),
        None => redacted,
    };
    let mut out = redacted.trim().to_string();
    while out.len() > MAX_ERROR_BYTES {
        out.pop();
    }
    out
}

/// 없으면 `Some(None)`, 양의 안전 정수면 `Some(Some(n))`, 그 밖(`null` 포함)은 `None`.
fn positive_safe(v: Option<&Value>) -> Option<Option<u64>> {
    match v {
        None => Some(None),
        Some(other) => safe_int(other).filter(|n| *n > 0).map(|n| Some(n as u64)),
    }
}

/// 원본 `parseState`.
fn parse_state(value: &Value) -> Result<State, String> {
    let Some(map) = value.as_object() else { return fail("Registry cache state is invalid.") };
    if map.get("version").and_then(safe_int) != Some(1) || !map.get("history").is_some_and(Value::is_array) {
        return fail("Registry cache state version is invalid.");
    }
    let active_revision = positive_safe(map.get("activeRevision")).ok_or("Registry cache activeRevision is invalid.")?;
    let highest_seen_revision = positive_safe(map.get("highestSeenRevision")).ok_or("Registry cache highestSeenRevision is invalid.")?;
    let highest_seen_manifest_sha256 = match map.get("highestSeenManifestSha256") {
        None => None,
        Some(Value::String(s)) if re_matches(&patterns().sha256, s) => Some(s.clone()),
        Some(_) => return fail("Registry cache highest manifest digest is invalid."),
    };
    if let Some(checked) = map.get("lastCheckedAt")
        && !checked.as_str().is_some_and(|s| parse_time_ms(s).is_some())
    {
        return fail("Registry cache check timestamp is invalid.");
    }
    if map.get("lastError").is_some_and(|e| !e.is_string()) {
        return fail("Registry cache error state is invalid.");
    }
    let last_checked_at = map.get("lastCheckedAt").and_then(Value::as_str).map(str::to_string);
    let last_error = map.get("lastError").and_then(Value::as_str).map(safe_error);
    let mut history = Vec::new();
    // 세대마다 스키마 검사가 무거워(프리셋 수천 개) 세대별로 나눠 돌린다. 결과는 원래 차례로 모은다.
    let entries = arr(&map["history"]);
    let parsed: Vec<Option<Generation>> = std::thread::scope(|scope| {
        let handles: Vec<_> = entries.iter().map(|entry| scope.spawn(move || parse_generation(entry))).collect();
        handles.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    for (index, generation) in parsed.into_iter().enumerate() {
        history.push(Arc::new(generation.ok_or_else(|| format!("Registry cache generation {index} is invalid."))?));
    }
    // 원본 `parseRegistryState`의 `{ ...state, version: 1, history, lastError }`: 파일의 칸 차례를 지키고 없는 칸은 뒤에 붙인다.
    let mut raw: Vec<(String, Option<Value>)> = map.iter().map(|(k, v)| (k.clone(), (k != "history").then(|| v.clone()))).collect();
    for key in ["version", "history", "lastError"] {
        js_slot(&mut raw, key);
    }
    Ok(State { active_revision, highest_seen_revision, highest_seen_manifest_sha256, history, last_checked_at, last_error, raw })
}

/// 자바스크립트 객체에 칸을 넣을 때처럼, 이미 있는 칸은 그 자리를 지키고 없는 칸만 뒤에 붙인다.
fn js_slot(raw: &mut Vec<(String, Option<Value>)>, key: &str) {
    if !raw.iter().any(|(k, _)| k == key) {
        raw.push((key.to_string(), None));
    }
}

fn parse_generation(entry: &Value) -> Option<Generation> {
    let g = entry.as_object()?;
    let get = |k: &str| g.get(k).unwrap_or(&Value::Null);
    if let Some(url) = g.get("manifestUrl") {
        let text = url.as_str()?;
        let parsed = url::Url::parse(text).ok()?;
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() || parsed.as_str() != text {
            return None;
        }
    }
    let retained_profiles = get("retainedProfiles").as_array().filter(|a| a.len() <= 4096 && a.iter().all(profile_schema))?.clone();
    let retained_presets = get("retainedPresets").as_array().filter(|a| a.len() <= 100_000 && a.iter().all(preset_schema))?.clone();
    let dynamic = get("retainedDynamicProviders");
    if !string_array(dynamic, 0, 128, provider_id, true) {
        return None;
    }
    let retained_from_revision = match g.get("retainedFromRevision") {
        None => None,
        Some(v) => Some(safe_int(v).filter(|n| *n > 0)? as u64),
    };
    let manifest_sha256 = get("manifestSha256").as_str().filter(|s| re_matches(&patterns().sha256, s))?.to_string();
    let accepted_at = get("acceptedAt").as_str().filter(|s| parse_time_ms(s).is_some())?.to_string();
    if g.get("etag").is_some_and(|e| !e.is_string()) || g.get("revoked").is_some_and(|r| !r.is_boolean()) {
        return None;
    }
    if let Some(origin) = g.get("manifestOrigin") {
        let text = origin.as_str().filter(|s| s.starts_with("https://"))?;
        if url::Url::parse(text).ok()?.origin().ascii_serialization() != text {
            return None;
        }
    }
    if !(manifest_schema(get("manifest")) && snapshot_schema(get("snapshot")) && profiles_schema(get("profiles")) && presets_schema(get("presets"))) {
        return None;
    }
    Some(Generation {
        manifest: get("manifest").clone(),
        snapshot: get("snapshot").clone(),
        profiles: get("profiles").clone(),
        presets: get("presets").clone(),
        manifest_sha256,
        retained_profiles,
        retained_presets,
        retained_dynamic_providers: arr(dynamic).iter().filter_map(Value::as_str).map(str::to_string).collect(),
        retained_from_revision,
        revoked: get("revoked").as_bool() == Some(true),
        accepted_at,
        etag: g.get("etag").and_then(Value::as_str).map(str::to_string),
        manifest_url: g.get("manifestUrl").and_then(Value::as_str).map(str::to_string),
        manifest_origin: g.get("manifestOrigin").and_then(Value::as_str).map(str::to_string),
    })
}

// ───────── 보존 출처와 상태 검증 ─────────

struct Retained {
    profiles: Vec<Value>,
    presets: Vec<Value>,
    dynamic_providers: Vec<String>,
}

/// 원본 `retainRemoved`: 다음 세대에서 빠졌지만 남겨야 하는 프로필·프리셋·동적 공급자.
fn retain_removed(previous: &Generation, profiles: &Value, presets: &Value) -> Retained {
    let next_profiles: HashSet<&str> = arr(&profiles["profiles"]).iter().filter_map(|p| p["id"].as_str()).collect();
    // `Map`처럼 처음 넣은 자리를 지키고 값은 나중 것으로 덮는다.
    let mut previous_profiles: Vec<(String, Value)> = Vec::new();
    for profile in previous.retained_profiles.iter().chain(arr(&previous.profiles["profiles"])) {
        let id = profile["id"].as_str().unwrap_or_default().to_string();
        match previous_profiles.iter_mut().find(|(k, _)| *k == id) {
            Some(slot) => slot.1 = profile.clone(),
            None => previous_profiles.push((id, profile.clone())),
        }
    }
    let next_by_id: HashMap<&str, &Value> = arr(&profiles["profiles"]).iter().filter_map(|p| Some((p["id"].as_str()?, p))).collect();
    let retained_profiles: Vec<Value> = previous_profiles.iter().filter(|(id, _)| !next_profiles.contains(id.as_str())).map(|(_, p)| p.clone()).collect();
    let previous_selectors: HashSet<String> = previous
        .retained_presets
        .iter()
        .chain(arr(&previous.presets["presets"]))
        .flat_map(|p| {
            let id = p["id"].as_str().unwrap_or_default();
            [format!("{}/{id}", p["provider"].as_str().unwrap_or_default()), id.to_string()]
        })
        .collect();
    let mut retained_selectors: HashSet<String> = HashSet::new();
    let mut selector_providers: HashSet<String> = HashSet::new();
    let changed = arr(&previous.profiles["profiles"]).iter().filter(|profile| {
        let id = profile["id"].as_str().unwrap_or_default();
        next_by_id.get(id).is_some_and(|replacement| canonical_json(&replacement["roleBindings"]) != canonical_json(&profile["roleBindings"]))
    });
    for profile in retained_profiles.iter().chain(changed) {
        for selector in binding_selectors(profile) {
            let identities = selector_identities(&selector);
            let keep = if identities.len() == 2 && identities.first().is_some_and(|first| previous_selectors.contains(first)) {
                identities.first().cloned().unwrap_or_default()
            } else {
                identities.last().cloned().unwrap_or_default()
            };
            if let Some(slash) = keep.find('/') {
                selector_providers.insert(keep[..slash].to_string());
            }
            retained_selectors.insert(keep);
        }
    }
    for preset in &previous.retained_presets {
        retained_selectors.insert(format!("{}/{}", preset["provider"].as_str().unwrap_or_default(), preset["id"].as_str().unwrap_or_default()));
    }
    let next_presets: HashSet<String> = arr(&presets["presets"]).iter().map(preset_key).collect();
    let mut previous_presets: Vec<(String, Value)> = Vec::new();
    for preset in previous.retained_presets.iter().chain(arr(&previous.presets["presets"])) {
        let key = preset_key(preset);
        match previous_presets.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = preset.clone(),
            None => previous_presets.push((key, preset.clone())),
        }
    }
    let next_dynamic: HashSet<&str> = arr(&profiles["dynamicProviders"]).iter().filter_map(Value::as_str).collect();
    let mut dynamic_providers: Vec<String> = Vec::new();
    for provider in previous.retained_dynamic_providers.iter().cloned().chain(arr(&previous.profiles["dynamicProviders"]).iter().filter_map(Value::as_str).map(str::to_string)) {
        if !dynamic_providers.contains(&provider) {
            dynamic_providers.push(provider);
        }
    }
    dynamic_providers.retain(|p| !next_dynamic.contains(p.as_str()) && selector_providers.contains(p));
    let presets = previous_presets
        .into_iter()
        .filter(|(key, preset)| {
            !next_presets.contains(key)
                && (retained_selectors.contains(&format!("{}/{}", preset["provider"].as_str().unwrap_or_default(), preset["id"].as_str().unwrap_or_default()))
                    || retained_selectors.contains(preset["id"].as_str().unwrap_or_default()))
        })
        .map(|(_, p)| p)
        .collect();
    Retained { profiles: retained_profiles, presets, dynamic_providers }
}

/// 원본 `validateStateGenerations`.
fn validate_state_generations(state: &State, v: &Verifier) -> Result<(), String> {
    let mut by_revision: BTreeMap<u64, &Arc<Generation>> = BTreeMap::new();
    for g in &state.history {
        if by_revision.insert(g.revision(), g).is_some() {
            return fail(format!("Registry history contains duplicate revision {}.", g.revision()));
        }
    }
    let highest = by_revision.keys().copied().max().unwrap_or(0);
    if let Some(active) = state.active_revision {
        match by_revision.get(&active) {
            None => return fail(format!("Registry selected revision {active} is missing from accepted history.")),
            Some(g) if g.revoked => return fail(format!("Registry selected revision {active} is revoked.")),
            _ => {}
        }
    }
    match state.highest_seen_revision {
        None => {
            if highest > 0 || state.highest_seen_manifest_sha256.is_some() {
                return fail("Registry highest-seen manifest checkpoint is incomplete.");
            }
        }
        Some(seen) => {
            let Some(sha) = &state.highest_seen_manifest_sha256 else { return fail("Registry highest-seen manifest checkpoint is incomplete.") };
            if seen < highest {
                return fail("Registry highest-seen revision is older than accepted history.");
            }
            if !by_revision.get(&seen).is_some_and(|g| &g.manifest_sha256 == sha) {
                return fail("Registry highest-seen manifest checkpoint is not bound to accepted history.");
            }
        }
    }
    let mut validated: HashSet<u64> = HashSet::new();
    let mut visiting: HashSet<u64> = HashSet::new();
    /// 보존 출처 검사 문맥: 세대 색인, 검증기, 검증 끝난 세대, 지금 따라가는 세대.
    type VisitCtx<'a> = (&'a BTreeMap<u64, &'a Arc<Generation>>, &'a Verifier<'a>, &'a mut HashSet<u64>, &'a mut HashSet<u64>);
    fn visit(g: &Arc<Generation>, depth: usize, ctx: &mut VisitCtx<'_>) -> Result<(), String> {
        if depth > MAX_RETENTION_ANCESTRY {
            return fail("Registry retained provenance ancestry exceeds its bound.");
        }
        let revision = g.revision();
        if ctx.2.contains(&revision) {
            return Ok(());
        }
        if !ctx.3.insert(revision) {
            return fail("Registry retained provenance contains a cycle.");
        }
        ctx.1.validate(g, g.revoked)?;
        if g.revoked && !ctx.1.keys.iter().find(|k| k.key_id == g.key_id()).is_some_and(|k| k.revoked_at.is_some()) {
            return fail(format!("Registry revoked generation key is not revoked: {}.", g.key_id()));
        }
        let has_retained = !g.retained_profiles.is_empty() || !g.retained_presets.is_empty() || !g.retained_dynamic_providers.is_empty();
        if has_retained != g.retained_from_revision.is_some() {
            return fail("Registry retained provenance binding is invalid.");
        }
        if let Some(from) = g.retained_from_revision {
            let Some(source) = ctx.0.get(&from).copied() else { return fail("Registry retained provenance source is missing.") };
            if source.revision() >= revision {
                return fail("Registry retained provenance source is not older than its consumer.");
            }
            visit(source, depth + 1, ctx)?;
            let expected = retain_removed(source, &g.profiles, &g.presets);
            let dynamic: Vec<Value> = g.retained_dynamic_providers.iter().map(|s| Value::String(s.clone())).collect();
            let expected_dynamic: Vec<Value> = expected.dynamic_providers.iter().map(|s| Value::String(s.clone())).collect();
            if canonical_json(&Value::Array(expected.profiles)) != canonical_json(&Value::Array(g.retained_profiles.clone()))
                || canonical_json(&Value::Array(expected.presets)) != canonical_json(&Value::Array(g.retained_presets.clone()))
                || canonical_json(&Value::Array(expected_dynamic)) != canonical_json(&Value::Array(dynamic))
            {
                return fail("Registry retained provenance content is invalid.");
            }
        }
        ctx.3.remove(&revision);
        ctx.2.insert(revision);
        Ok(())
    }
    let mut ctx = (&by_revision, v, &mut validated, &mut visiting);
    for g in &state.history {
        visit(g, 0, &mut ctx)?;
    }
    Ok(())
}

// ───────── 두 사본 복구(읽기 경로) ─────────

/// 원본 `ParsedRegistryState`.
struct Parsed {
    present: bool,
    state: Option<State>,
    error: Option<String>,
}

/// 원본 `RegistryStateEvidence`.
struct Evidence {
    state: State,
    fully_verified: bool,
    verified: Vec<Arc<Generation>>,
    all_verified: bool,
    duplicate_revision: bool,
    max_unverified_revision: Option<u64>,
    active_revision: Option<u64>,
    floor: Option<(u64, String)>,
    unverified_checkpoint_revision: Option<u64>,
    reset_shaped: bool,
}

/// 원본 `verifyGenerationForRecovery`.
fn verify_for_recovery(g: &Arc<Generation>, v: &Verifier) -> Option<Arc<Generation>> {
    if v.validate(g, false).is_ok() {
        return Some(g.clone());
    }
    v.validate(g, true).ok()?;
    let mut revoked = (**g).clone();
    revoked.revoked = true;
    Some(Arc::new(revoked))
}

/// 원본 `verifyManifestCheckpointForRecovery`.
fn verify_checkpoint(g: &Generation, keys: &[TrustedKey]) -> bool {
    manifest_schema(&g.manifest)
        && assert_safe_document(&g.manifest, "$").is_ok()
        && verify_manifest(&g.manifest, keys, true).is_ok()
        && assert_manifest_bindings(&g.manifest).is_ok()
        && sha256_hex(canonical_json(&g.manifest).as_bytes()) == g.manifest_sha256
}

/// 원본 `inspectStateEvidence`.
fn inspect(parsed: &Parsed, v: &Verifier) -> Option<Evidence> {
    let state = parsed.state.clone()?;
    let fully_verified = validate_state_generations(&state, v).is_ok();
    let verified: Vec<Arc<Generation>> = state.history.iter().filter_map(|g| verify_for_recovery(g, v)).collect();
    let mut seen = HashSet::new();
    let duplicate_revision = state.history.iter().any(|g| !seen.insert(g.revision()));
    let verified_revisions: HashSet<u64> = verified.iter().map(|g| g.revision()).collect();
    let max_unverified_revision = state.history.iter().map(|g| g.revision()).filter(|r| !verified_revisions.contains(r)).max();
    let by_revision: HashMap<u64, &Arc<Generation>> = verified.iter().map(|g| (g.revision(), g)).collect();
    let active_revision = state.active_revision.filter(|a| by_revision.get(a).is_some_and(|g| !g.revoked));
    let mut floor = None;
    let mut unverified_checkpoint_revision = None;
    if let (Some(seen_rev), Some(sha)) = (state.highest_seen_revision, &state.highest_seen_manifest_sha256) {
        if by_revision.get(&seen_rev).is_some_and(|g| &g.manifest_sha256 == sha) {
            floor = Some((seen_rev, sha.clone()));
        } else {
            let candidate = state.history.iter().find(|g| g.revision() == seen_rev);
            if candidate.is_some_and(|c| &c.manifest_sha256 == sha && verify_checkpoint(c, v.keys)) {
                floor = Some((seen_rev, sha.clone()));
            } else if candidate.is_some() {
                unverified_checkpoint_revision = Some(seen_rev);
            }
        }
    }
    for g in &verified {
        if floor.as_ref().is_none_or(|(r, _)| g.revision() > *r) {
            floor = Some((g.revision(), g.manifest_sha256.clone()));
        }
    }
    let reset_shaped = state.history.is_empty() && state.active_revision.is_none() && state.highest_seen_revision.is_none();
    Some(Evidence {
        all_verified: verified.len() == state.history.len(),
        state,
        fully_verified,
        verified,
        duplicate_revision,
        max_unverified_revision,
        active_revision,
        floor,
        unverified_checkpoint_revision,
        reset_shaped,
    })
}

#[derive(Clone, Copy, Default)]
struct RecoverOptions {
    allow_invalid_primary_fallback: bool,
    allow_unreadable_primary_fallback: bool,
    /// 읽기 전용 경로는 주 사본이 깨져도 완전히 검증된 뒷사본(과 반롤백 하한)을 돌려줄 수 있다(#8278).
    allow_verified_backup_for_unreadable_primary: bool,
}

/// 원본 `recoverStateCopiesSync`.
fn recover_state_copies(primary: &Parsed, backup: &Parsed, v: &Verifier, opts: RecoverOptions) -> Result<State, String> {
    if !primary.present && !backup.present {
        // 원본 `{ version: 1, history: [] }`.
        return Ok(State { raw: vec![("version".into(), None), ("history".into(), None)], ..State::default() });
    }
    let primary_evidence = inspect(primary, v);
    let backup_evidence = inspect(backup, v);
    if primary.error.is_some()
        && !opts.allow_unreadable_primary_fallback
        && !(opts.allow_verified_backup_for_unreadable_primary && backup_evidence.as_ref().is_some_and(|b| b.fully_verified))
    {
        return fail("Registry primary cache state is unreadable.");
    }
    if let Some(e) = &primary_evidence
        && !opts.allow_invalid_primary_fallback
        && !e.reset_shaped
        && (!e.all_verified || e.duplicate_revision)
    {
        validate_state_generations(&e.state, v)?;
    }
    if let Some(b) = &backup_evidence
        && (!b.all_verified || b.duplicate_revision)
        && primary_evidence.as_ref().is_none_or(|p| !p.fully_verified || p.reset_shaped)
    {
        return fail("Registry backup cache contains an unverifiable accepted generation.");
    }
    let evidences: Vec<&Evidence> = primary_evidence.iter().chain(backup_evidence.iter()).collect();
    let mut by_revision: BTreeMap<u64, Arc<Generation>> = BTreeMap::new();
    for e in &evidences {
        for g in &e.verified {
            match by_revision.get(&g.revision()) {
                Some(existing) if existing.manifest_sha256 != g.manifest_sha256 => {
                    return fail(format!("Registry cache contains conflicting verified revision {}.", g.revision()));
                }
                Some(existing) if !(g.revoked && !existing.revoked) => {}
                _ => {
                    by_revision.insert(g.revision(), g.clone());
                }
            }
        }
    }
    let floor = evidences.iter().filter_map(|e| e.floor.clone()).max_by_key(|(r, _)| *r);
    let floor_revision = floor.as_ref().map_or(0, |(r, _)| *r);
    if let Some(p) = &primary_evidence {
        if p.unverified_checkpoint_revision.is_some_and(|r| r > floor_revision || floor.is_none()) {
            return fail("Registry primary cache anti-rollback checkpoint is unverifiable.");
        }
        if p.max_unverified_revision.is_some_and(|r| r > floor_revision || floor.is_none()) {
            return fail("Registry primary cache contains a revision without a verified checkpoint.");
        }
    }
    let primary_usable = primary_evidence.as_ref().is_some_and(|p| if !p.reset_shaped { backup_evidence.is_none() || p.fully_verified } else { backup_evidence.is_none() });
    let preferred: Option<&Evidence> = if primary_usable || (primary_evidence.is_some() && primary.error.is_none()) {
        primary_evidence.as_ref()
    } else {
        backup_evidence.as_ref().or(primary_evidence.as_ref())
    };
    let active_revision = preferred.and_then(|p| p.active_revision).filter(|a| by_revision.contains_key(a));
    let mut history: Vec<Arc<Generation>> = by_revision.into_values().collect();
    history.reverse();
    let had_invalid_copy = (primary.present && (primary.error.is_some() || !primary_evidence.as_ref().is_some_and(|e| e.fully_verified)))
        || (backup.present && (backup.error.is_some() || !backup_evidence.as_ref().is_some_and(|e| e.fully_verified)));
    let first_run = !had_invalid_copy && !evidences.is_empty() && evidences.iter().all(|e| e.reset_shaped) && floor.is_none();
    if floor.is_none() && !first_run {
        return fail("Registry cache anti-rollback checkpoint cannot be reconstructed.");
    }
    let recovered = State {
        active_revision,
        highest_seen_revision: floor.as_ref().map(|f| f.0),
        highest_seen_manifest_sha256: floor.as_ref().map(|f| f.1.clone()),
        history,
        last_checked_at: preferred.and_then(|p| p.state.last_checked_at.clone()),
        last_error: preferred.and_then(|p| p.state.last_error.clone()),
        // 원본 `{ ...(preferred?.state ?? {}), version, activeRevision, highestSeenRevision, highestSeenManifestSha256, history, lastCheckedAt, lastError }`.
        raw: {
            let mut raw = preferred.map(|p| p.state.raw.clone()).unwrap_or_default();
            for key in ["version", "activeRevision", "highestSeenRevision", "highestSeenManifestSha256", "history", "lastCheckedAt", "lastError"] {
                js_slot(&mut raw, key);
            }
            raw
        },
    };
    if let Err(error) = validate_state_generations(&recovered, v) {
        let Some(p) = preferred.filter(|p| p.fully_verified) else { return Err(error) };
        if p.state.highest_seen_revision.is_some_and(|seen| floor.as_ref().is_some_and(|f| seen >= f.0)) {
            return Ok(p.state.clone());
        }
        return Err(error);
    }
    Ok(recovered)
}

/// 원본 `recoverLatestVerifiedGeneration`·`recoverRevokedGenerations`·`recoveryStateFromGeneration`·`recoverStateForRead`.
fn recover_state_for_read(state: State, v: &Verifier) -> Result<State, String> {
    let Err(error) = validate_state_generations(&state, v) else { return Ok(state) };
    let revoked_key = |g: &Generation| v.keys.iter().find(|k| k.key_id == g.key_id()).is_some_and(|k| k.revoked_at.is_some());
    if !state.history.iter().any(|g| revoked_key(g)) {
        return Err(error);
    }
    let latest = state.history.iter().filter(|g| v.validate(g, false).is_ok()).max_by_key(|g| g.revision()).cloned();
    let mut revoked: BTreeMap<u64, Arc<Generation>> = BTreeMap::new();
    for g in state.history.iter().filter(|g| revoked_key(g)) {
        if v.validate(g, true).is_ok() {
            let mut copy = (**g).clone();
            copy.revoked = true;
            revoked.insert(g.revision(), Arc::new(copy));
        }
    }
    let mut history: Vec<Arc<Generation>> = latest.iter().cloned().chain(revoked.into_values().rev()).collect();
    history.sort_by_key(|g| std::cmp::Reverse(g.revision()));
    let active_revision = latest.as_ref().map(|g| g.revision());
    let prior_floor = state.highest_seen_revision;
    let prior_floor_generation = prior_floor.and_then(|f| {
        history.iter().find(|g| g.revision() == f && Some(&g.manifest_sha256) == state.highest_seen_manifest_sha256.as_ref() && g.revoked).cloned()
    });
    let floor: Option<Arc<Generation>> = match (&prior_floor_generation, &latest) {
        (Some(p), _) if prior_floor.unwrap_or(0) > active_revision.unwrap_or(0) => Some(p.clone()),
        (_, Some(g)) => Some(g.clone()),
        (p, None) => p.clone(),
    };
    let mut bounded: Vec<Arc<Generation>> = history.iter().take(MAX_HISTORY).cloned().collect();
    let recovered = if prior_floor.is_some() && prior_floor_generation.is_none() && prior_floor.unwrap_or(0) > active_revision.unwrap_or(0) {
        State { active_revision, highest_seen_revision: prior_floor, highest_seen_manifest_sha256: state.highest_seen_manifest_sha256.clone(), history: bounded, ..State::default() }
    } else {
        if let Some(f) = &floor
            && !bounded.iter().any(|g| g.revision() == f.revision())
            && let Some(found) = history.iter().find(|g| g.revision() == f.revision())
        {
            bounded.push(found.clone());
        }
        match floor {
            None => State { history: bounded, ..State::default() },
            Some(f) => State { active_revision, highest_seen_revision: Some(f.revision()), highest_seen_manifest_sha256: Some(f.manifest_sha256.clone()), history: bounded, ..State::default() },
        }
    };
    validate_state_generations(&recovered, v)?;
    Ok(recovered)
}

// ───────── 파일 읽기·제어·공개 진입점 ─────────

fn registry_root(agent_dir: &Path) -> PathBuf {
    agent_dir.join("model-presets")
}

/// 원본 `readRegistryBytesSync`: 심볼릭 링크·일반 파일 아님·크기 초과를 거절하고, 여는 동안 신원이 바뀌면 거절한다.
fn read_registry_bytes(file: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let before = match std::fs::symlink_metadata(file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !before.file_type().is_file() {
        return fail("Registry cache path is not a regular file.");
    }
    if before.len() > MAX_STATE_BYTES {
        return fail("Registry cache is oversized.");
    }
    let mut handle = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file).map_err(|e| e.to_string())?;
    let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| a.file_type().is_file() && b.file_type().is_file() && a.dev() == b.dev() && a.ino() == b.ino();
    let opened = handle.metadata().map_err(|e| e.to_string())?;
    if !same(&before, &opened) {
        return fail("Registry cache path changed while opening.");
    }
    let mut bytes = Vec::new();
    (&mut handle).take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return fail("Registry cache is oversized.");
    }
    let after = std::fs::symlink_metadata(file).map_err(|_| "Registry cache path changed while reading.".to_string())?;
    if !same(&opened, &handle.metadata().map_err(|e| e.to_string())?) || !same(&opened, &after) {
        return fail("Registry cache path changed while reading.");
    }
    Ok(Some(bytes))
}

fn parse_copy(bytes: &Result<Option<Vec<u8>>, String>) -> Parsed {
    match bytes {
        Ok(None) => Parsed { present: false, state: None, error: None },
        Err(e) => Parsed { present: true, state: None, error: Some(e.clone()) },
        Ok(Some(b)) => match serde_json::from_slice::<Value>(b).map_err(|e| e.to_string()).and_then(|v| parse_state(&v)) {
            Ok(state) => Parsed { present: true, state: Some(state), error: None },
            Err(e) => Parsed { present: true, state: None, error: Some(e) },
        },
    }
}

/// 원본 `loadControlSync`: `(disabled, pinnedRevision)`.
fn load_control(agent_dir: &Path) -> Result<(bool, Option<u64>), String> {
    let Some(bytes) = read_registry_bytes(&registry_root(agent_dir).join("control.json"))? else { return Ok((false, None)) };
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let Some(map) = value.as_object() else { return fail("Registry control state is invalid.") };
    let Some(disabled) = map.get("disabled").and_then(Value::as_bool).filter(|_| map.get("version").and_then(safe_int) == Some(1)) else {
        return fail("Registry control version is invalid.");
    };
    let pinned = positive_safe(map.get("pinnedRevision")).ok_or("Registry pin is invalid.")?;
    Ok((disabled, pinned))
}

/// 원본 `environmentDisabled`(`GJC_MODEL_PRESET_REGISTRY_DISABLED`).
fn environment_disabled() -> bool {
    std::env::var("GJC_MODEL_PRESET_REGISTRY_DISABLED").is_ok_and(|v| re_matches(&patterns().env_truthy, &v))
}

/// 원본 `quarantineUnreadableStateCopies`(#8278): 존재하는 사본이 모두 해석에 실패할 때만 이름에
/// `.unreadable-<timestamp>`을 붙여 격리한다(하나라도 해석되면 반롤백 하한 보호를 위해 손대지 않고 `Ok(false)`).
pub fn quarantine_unreadable_state_copies(agent_dir: &Path) -> Result<bool, String> {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true).replace([':', '.'], "-");
    quarantine_unreadable_state_copies_with_suffix(agent_dir, &format!(".unreadable-{ts}"))
}

fn quarantine_unreadable_state_copies_with_suffix(agent_dir: &Path, suffix: &str) -> Result<bool, String> {
    let root = registry_root(agent_dir);
    let paths = [root.join("state.json"), root.join("state.backup.json")];
    let copies: Vec<(PathBuf, Parsed)> = paths
        .into_iter()
        .map(|file| {
            let parsed = parse_copy(&read_registry_bytes(&file));
            (file, parsed)
        })
        .collect();
    let present: Vec<&PathBuf> = copies.iter().filter(|(_, p)| p.present).map(|(f, _)| f).collect();
    if present.is_empty() || copies.iter().any(|(_, p)| p.present && p.error.is_none()) {
        return Ok(false);
    }
    for file in present {
        let mut target = file.as_os_str().to_os_string();
        target.push(suffix);
        std::fs::rename(file, PathBuf::from(target)).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

type ParsedStatePassCache = Option<Vec<(Vec<u8>, State)>>;

// 한 동기 패스 안에서 바이트가 같은 상태 사본의 파싱 결과를 공유한다(`51bcb553ec`).
std::thread_local! {
    static PARSED_STATE_PASS: std::cell::RefCell<ParsedStatePassCache> = const { std::cell::RefCell::new(None) };
}

fn parse_copy_shared(bytes: &Result<Option<Vec<u8>>, String>) -> Parsed {
    let Ok(Some(raw)) = bytes else {
        return parse_copy(bytes);
    };
    let hit = PARSED_STATE_PASS.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|entries| entries.iter().find(|(b, _)| b == raw).map(|(_, s)| s.clone()))
    });
    if let Some(state) = hit {
        return Parsed { present: true, state: Some(state), error: None };
    }
    let parsed = parse_copy(bytes);
    if let Some(state) = &parsed.state {
        PARSED_STATE_PASS.with(|cell| {
            if let Some(entries) = cell.borrow_mut().as_mut() {
                entries.push((raw.clone(), state.clone()));
            }
        });
    }
    parsed
}

/// 한 동기 패스 범위 동안 바이트 동일 `state.json`·`state.backup.json`의 파싱을 공유하고 패스 종료 시 메모를 비운다(`51bcb553ec`).
pub fn with_parsed_state_pass<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            if self.0 {
                PARSED_STATE_PASS.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            }
        }
    }
    let installed = PARSED_STATE_PASS.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(Vec::new());
            true
        } else {
            false
        }
    });
    let _guard = Reset(installed);
    f()
}

fn failed(error: String, disabled: bool, pinned_revision: Option<u64>) -> Accepted {
    Accepted { error: Some(safe_error(&error)), disabled, pinned_revision, ..Accepted::default() }
}

/// 원본 `loadAcceptedModelPresetRegistryUncached`(신뢰 키를 주입받는다).
pub fn load_with_keys(agent_dir: &Path, keys: &[TrustedKey]) -> Accepted {
    if environment_disabled() {
        return Accepted { disabled: true, ..Accepted::default() };
    }
    let (disabled, pinned) = match load_control(agent_dir) {
        Ok(c) => c,
        Err(e) => return failed(e, false, None),
    };
    if disabled {
        return Accepted { disabled: true, pinned_revision: pinned, ..Accepted::default() };
    }
    with_parsed_state_pass(|| {
        let v = Verifier { keys, memo: Mutex::new(HashMap::new()) };
        let opts = RecoverOptions { allow_verified_backup_for_unreadable_primary: true, ..RecoverOptions::default() };
        let outcome = read_state_with_options(agent_dir, &v, opts).and_then(|(state, _)| accepted_from_state(state, pinned, &v));
        match outcome {
            Ok(accepted) => accepted,
            Err(e) => failed(e, false, pinned),
        }
    })
}

/// 두 사본(`state.json`·`state.backup.json`)을 읽어 원본 `recoverStateCopiesSync`로 하나의 상태를 고른다.
/// 반환값의 두 번째 불리언은 `state.json` 자체가 읽기·파싱에 실패했는지다(검증된 뒷사본 폴백 진단용).
fn read_state_with_options(agent_dir: &Path, v: &Verifier, opts: RecoverOptions) -> Result<(State, bool), String> {
    let root = registry_root(agent_dir);
    let primary_bytes = read_registry_bytes(&root.join("state.json"));
    let backup_bytes = read_registry_bytes(&root.join("state.backup.json"));
    let primary = parse_copy_shared(&primary_bytes);
    // 바이트가 같은 사본은 같은 해석 결과를 공유한다(검증 메모가 그대로 맞는다).
    let backup = match (&primary_bytes, &backup_bytes) {
        (Ok(Some(a)), Ok(Some(b))) if a == b => Parsed { present: true, state: primary.state.clone(), error: primary.error.clone() },
        _ => parse_copy_shared(&backup_bytes),
    };
    for copy in [&primary, &backup] {
        if let Some(state) = &copy.state {
            v.warm(&state.history);
        }
    }
    let state = recover_state_copies(&primary, &backup, v, opts)?;
    Ok((state, primary.error.is_some()))
}

fn read_state(agent_dir: &Path, v: &Verifier) -> Result<State, String> {
    read_state_with_options(agent_dir, v, RecoverOptions::default()).map(|(state, _)| state)
}

/// 원본 `readFailureDiagnostic`: `failure.json`의 `lastError`(판이 1이고 문자열일 때만, `safeError`로 다듬음).
fn read_failure_diagnostic(agent_dir: &Path) -> Option<String> {
    let bytes = std::fs::read(registry_root(agent_dir).join("failure.json")).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let map = value.as_object()?;
    (map.get("version") == Some(&Value::from(1))).then_some(())?;
    map.get("lastError")?.as_str().map(safe_error)
}

/// 원본 `getModelPresetRegistryStatus`(`model-preset-registry.ts:2883`): `gjc model-presets status`가 내는 상태.
/// 칸 차례는 원본 `JSON.stringify`와 같고, 값이 없는(`undefined`) 칸은 뺀다.
pub fn status_with_keys(agent_dir: &Path, keys: &[TrustedKey]) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("contractVersion".into(), CONTRACT_VERSION.into());
    if environment_disabled() {
        out.insert("source".into(), "embedded".into());
        out.insert("cacheHealth".into(), "empty".into());
        out.insert("disabled".into(), true.into());
        for key in ["retainedProfiles", "retainedPresets", "historyRevisions"] {
            out.insert(key.into(), Value::Array(Vec::new()));
        }
        out.insert("profileCount".into(), 0.into());
        out.insert("presetCount".into(), 0.into());
        return Value::Object(out);
    }
    let v = Verifier { keys, memo: Mutex::new(HashMap::new()) };
    let mut control = (false, None);
    let mut state = State::default();
    let mut load_error: Option<String> = None;
    let mut failure_diagnostic = None;
    let opts = RecoverOptions { allow_verified_backup_for_unreadable_primary: true, ..RecoverOptions::default() };
    let mut cache_health = with_parsed_state_pass(|| match load_control(agent_dir).and_then(|c| read_state_with_options(agent_dir, &v, opts).map(|(s, primary_err)| (c, s, primary_err))) {
        Ok((c, s, primary_err)) => {
            control = c;
            let mut health = if s.history.is_empty() { "empty" } else { "valid" };
            if primary_err {
                // 검증된 뒷사본으로 서비스 중이더라도 주 사본 손상 진단은 유지한다(#8278).
                health = "corrupt";
                load_error = Some("Registry primary cache state is unreadable.".to_string());
            }
            if s.history.is_empty() && s.last_error.is_none() {
                failure_diagnostic = read_failure_diagnostic(agent_dir);
            }
            state = s;
            health
        }
        Err(e) => {
            load_error = Some(safe_error(&e));
            "corrupt"
        }
    });
    let (control_disabled, pinned) = control;
    let disabled = control_disabled;
    let pinned_generation = pinned.and_then(|p| state.history.iter().find(|g| g.revision() == p));
    let stale_pin = pinned.is_some() && pinned_generation.is_none_or(|g| g.revoked);
    let revision = if stale_pin { state.active_revision } else { pinned.or(state.active_revision) };
    let generation = revision.and_then(|r| state.history.iter().find(|g| g.revision() == r));
    if let Some(r) = revision
        && generation.is_none()
    {
        cache_health = "corrupt";
        load_error = Some(format!("Registry selected revision {r} is missing from accepted history."));
    }
    let mut valid: Option<&Arc<Generation>> = None;
    if let Some(g) = generation
        && !disabled
    {
        match v.validate(g, false) {
            Ok(()) => valid = Some(g),
            Err(e) => {
                cache_health = "corrupt";
                load_error = Some(safe_error(&e));
            }
        }
    }
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.insert(key.into(), value);
        }
    };
    let signed = valid.map(|g| &g.manifest["signed"]);
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(|s| Value::String(s.to_string()));
    put("source", Some(if valid.is_some() { "registry" } else { "embedded" }.into()));
    put("cacheHealth", Some(cache_health.into()));
    put("activeRevision", valid.map(|g| g.revision().into()));
    put("activeRevisionId", text(signed.map(|s| &s["revision"])));
    put("highestSeenRevision", state.highest_seen_revision.map(Value::from));
    put("manifestSha256", valid.map(|g| g.manifest_sha256.clone().into()));
    put("snapshotSha256", text(signed.map(|s| &s["snapshot"]["sha256"])));
    put("profilesSha256", text(signed.map(|s| &s["contents"]["profiles"]["sha256"])));
    put("presetsSha256", text(signed.map(|s| &s["contents"]["presets"]["sha256"])));
    put("keyId", valid.map(|g| g.key_id().into()));
    put("sourceRevision", text(signed.map(|s| &s["provenance"]["sourceRevision"])));
    put("acceptedAt", valid.map(|g| g.accepted_at.clone().into()));
    put("publishedAt", text(signed.map(|s| &s["publishedAt"])));
    put("lastCheckedAt", state.last_checked_at.clone().map(Value::from));
    put("lastError", load_error.or(state.last_error.clone()).or(failure_diagnostic).map(Value::from));
    put("disabled", Some(disabled.into()));
    put("pinnedRevision", if stale_pin { None } else { pinned.map(Value::from) });
    let retained_profiles: Vec<Value> = valid.map(|g| g.retained_profiles.iter().filter_map(|p| p["id"].as_str()).map(Value::from).collect()).unwrap_or_default();
    let retained_presets: Vec<Value> = valid
        .map(|g| g.retained_presets.iter().map(|p| Value::from(format!("{}/{}", p["provider"].as_str().unwrap_or_default(), p["id"].as_str().unwrap_or_default()))).collect())
        .unwrap_or_default();
    put("retainedProfiles", Some(Value::Array(retained_profiles)));
    put("retainedPresets", Some(Value::Array(retained_presets)));
    let mut history: Vec<u64> = state.history.iter().map(|g| g.revision()).collect();
    history.sort_unstable_by(|a, b| b.cmp(a));
    put("historyRevisions", Some(history.into()));
    put("profileCount", Some(valid.map_or(0, |g| arr(&g.profiles["profiles"]).len() + g.retained_profiles.len()).into()));
    put("presetCount", Some(valid.map_or(0, |g| arr(&g.presets["presets"]).len() + g.retained_presets.len()).into()));
    Value::Object(out)
}

/// 내장 신뢰 키로 읽는 [`status_with_keys`].
pub fn status(agent_dir: &Path) -> Value {
    status_with_keys(agent_dir, &builtin_trusted_keys())
}

/// 원본 `humanStatus`(`cli/model-presets-cli.ts`).
pub fn human_status(status: &Value) -> String {
    let field = |k: &str| status.get(k).filter(|v| !v.is_null());
    let shown = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let or_none = |v: Option<&Value>| v.map_or_else(|| "none".to_string(), shown);
    let list = |k: &str| field(k).and_then(Value::as_array).map(|a| a.iter().map(shown).collect::<Vec<_>>()).unwrap_or_default();
    let history = list("historyRevisions");
    let mut lines = vec![
        format!("source: {}", or_none(field("source"))),
        format!("cache: {}", or_none(field("cacheHealth"))),
        format!("contract: {}", or_none(field("contractVersion"))),
        format!("active revision: {}", or_none(field("activeRevisionId").or(field("activeRevision")))),
        format!("highest seen revision: {}", or_none(field("highestSeenRevision"))),
        format!("pinned revision: {}", or_none(field("pinnedRevision"))),
        format!("disabled: {}", if field("disabled").and_then(Value::as_bool) == Some(true) { "yes" } else { "no" }),
        format!("profiles: {}", or_none(field("profileCount"))),
        format!("model presets: {}", or_none(field("presetCount"))),
        format!("history: {}", if history.is_empty() { "none".to_string() } else { history.join(", ") }),
    ];
    for (key, label) in [
        ("manifestSha256", "manifest sha256"),
        ("snapshotSha256", "snapshot sha256"),
        ("profilesSha256", "profiles sha256"),
        ("presetsSha256", "presets sha256"),
        ("keyId", "signature key"),
        ("sourceRevision", "source revision"),
        ("acceptedAt", "accepted"),
        ("lastCheckedAt", "last checked"),
    ] {
        if let Some(value) = field(key).filter(|v| v.as_str() != Some("")) {
            lines.push(format!("{label}: {}", shown(value)));
        }
    }
    let retained_profiles = list("retainedProfiles");
    if !retained_profiles.is_empty() {
        lines.push(format!("retained removed profiles: {}", retained_profiles.join(", ")));
    }
    let retained_presets = list("retainedPresets");
    if !retained_presets.is_empty() {
        lines.push(format!("retained removed presets: {}", retained_presets.join(", ")));
    }
    if let Some(error) = field("lastError").filter(|v| v.as_str() != Some("")) {
        lines.push(format!("last error: {}", shown(error)));
    }
    format!("{}\n", lines.join("\n"))
}

/// 원본 `acceptedRegistryFromState`.
fn accepted_from_state(state: State, pinned: Option<u64>, v: &Verifier) -> Result<Accepted, String> {
    let state = recover_state_for_read(state, v)?;
    let pinned_generation = pinned.and_then(|p| state.history.iter().find(|g| g.revision() == p));
    let stale_pin = pinned.is_some() && pinned_generation.is_none_or(|g| g.revoked);
    let revision = if stale_pin { state.active_revision } else { pinned.or(state.active_revision) };
    let pinned_revision = if stale_pin { None } else { pinned };
    let generation = revision.and_then(|r| state.history.iter().find(|g| g.revision() == r));
    let Some(g) = generation else {
        if let Some(r) = revision {
            return fail(format!("Registry selected revision {r} is missing from accepted history."));
        }
        return Ok(Accepted { pinned_revision, ..Accepted::default() });
    };
    v.validate(g, false)?;
    let mut dynamic: Vec<String> = Vec::new();
    for p in g.retained_dynamic_providers.iter().cloned().chain(arr(&g.profiles["dynamicProviders"]).iter().filter_map(Value::as_str).map(str::to_string)) {
        if !dynamic.contains(&p) {
            dynamic.push(p);
        }
    }
    let signed = &g.manifest["signed"];
    let presets = generation_presets(g);
    let profiles = generation_profiles(g, &presets);
    Ok(Accepted {
        profiles,
        presets,
        dynamic_providers: dynamic,
        revision: Some(g.revision()),
        revision_id: signed["revision"].as_str().map(str::to_string),
        manifest_sha256: Some(g.manifest_sha256.clone()),
        key_id: Some(g.key_id().to_string()),
        source_revision: signed["provenance"]["sourceRevision"].as_str().map(str::to_string),
        retained_profiles: g.retained_profiles.iter().filter_map(|p| p["id"].as_str().map(str::to_string)).collect(),
        retained_presets: g.retained_presets.iter().map(|p| format!("{}/{}", p["provider"].as_str().unwrap_or_default(), p["id"].as_str().unwrap_or_default())).collect(),
        error: None,
        disabled: false,
        pinned_revision,
    })
}

/// 세 파일(state·backup·control)의 지문. 하나라도 읽을 수 없으면 `None`(원본처럼 메모하지 않는다).
fn fingerprint(agent_dir: &Path) -> Option<String> {
    let root = registry_root(agent_dir);
    let mut parts = Vec::new();
    for name in ["state.json", "state.backup.json", "control.json"] {
        match read_registry_bytes(&root.join(name)) {
            Ok(None) => parts.push("absent".to_string()),
            Ok(Some(bytes)) => parts.push(sha256_hex(&bytes)),
            Err(_) => return None,
        }
    }
    Some(parts.join("|"))
}

/// 원본 `loadAcceptedModelPresetRegistry`: 내용 지문이 같으면 한 프로세스 안에서 다시 검증하지 않는다.
pub fn load_accepted(agent_dir: &Path) -> Accepted {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (String, Accepted)>>> = OnceLock::new();
    if environment_disabled() {
        return load_with_keys(agent_dir, &builtin_trusted_keys());
    }
    let Some(print) = fingerprint(agent_dir) else { return load_with_keys(agent_dir, &builtin_trusted_keys()) };
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((cached, value)) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(agent_dir)
        && *cached == print
    {
        return value.clone();
    }
    let value = load_with_keys(agent_dir, &builtin_trusted_keys());
    if fingerprint(agent_dir).as_deref() == Some(print.as_str()) {
        cache.lock().unwrap_or_else(|p| p.into_inner()).insert(agent_dir.to_path_buf(), (print, value.clone()));
    }
    value
}

// ───────── 쓰기: 고정·되돌리기·끄기(원본 `setModelPresetRegistryPin`·`rollbackModelPresetRegistry`·`setModelPresetRegistryDisabled`) ─────────

/// 원본 `AcceptedGeneration`을 `JSON.stringify`할 때의 칸 차례(`undefined` 칸은 빠진다).
fn generation_json(g: &Generation) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("manifest".into(), g.manifest.clone());
    out.insert("snapshot".into(), g.snapshot.clone());
    out.insert("profiles".into(), g.profiles.clone());
    out.insert("presets".into(), g.presets.clone());
    out.insert("manifestSha256".into(), g.manifest_sha256.clone().into());
    out.insert("acceptedAt".into(), g.accepted_at.clone().into());
    for (key, value) in [("etag", &g.etag), ("manifestUrl", &g.manifest_url), ("manifestOrigin", &g.manifest_origin)] {
        if let Some(v) = value {
            out.insert(key.into(), v.clone().into());
        }
    }
    out.insert("retainedProfiles".into(), Value::Array(g.retained_profiles.clone()));
    out.insert("retainedPresets".into(), Value::Array(g.retained_presets.clone()));
    out.insert("retainedDynamicProviders".into(), g.retained_dynamic_providers.iter().cloned().map(Value::from).collect());
    if let Some(r) = g.retained_from_revision {
        out.insert("retainedFromRevision".into(), r.into());
    }
    out.insert("revoked".into(), g.revoked.into());
    Value::Object(out)
}

/// `RegistryState`를 원본이 쓰는 모양으로: 읽은 객체의 칸 차례와 모르는 칸을 지키고 아는 칸은 지금 값으로 채운다.
fn state_json(state: &State) -> Value {
    let mut out = serde_json::Map::new();
    for (key, raw) in &state.raw {
        let value = match key.as_str() {
            "version" => Some(Value::from(1)),
            "activeRevision" => state.active_revision.map(Value::from),
            "highestSeenRevision" => state.highest_seen_revision.map(Value::from),
            "highestSeenManifestSha256" => state.highest_seen_manifest_sha256.clone().map(Value::from),
            "history" => Some(state.history.iter().map(|g| generation_json(g)).collect()),
            "lastCheckedAt" => state.last_checked_at.clone().map(Value::from),
            "lastError" => state.last_error.clone().map(Value::from),
            _ => raw.clone(),
        };
        if let Some(value) = value {
            out.insert(key.clone(), value);
        }
    }
    Value::Object(out)
}

/// 원본 `writeAtomicJson`: 같은 폴더의 임시 파일(`<파일>.<pid>.<uuid>.tmp`, 0600)에 쓰고 fsync한 뒤 바꿔치기하고 폴더를 fsync한다.
fn write_atomic_json(file: &Path, value: &Value) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = file.parent().ok_or("Registry cache path is invalid.")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    let serialized = format!("{}\n", serde_json::to_string(value).map_err(|e| e.to_string())?);
    if file.file_name().is_some_and(|n| n == "state.json") && serialized.len() as u64 - 1 > MAX_STATE_BYTES {
        return fail("Registry cache state exceeds its durable size limit.");
    }
    let temporary = dir.join(format!("{}.{}.{}.tmp", file.file_name().and_then(|n| n.to_str()).unwrap_or_default(), std::process::id(), uuid::Uuid::new_v4()));
    let written = (|| {
        let mut handle = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        handle.write_all(serialized.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        std::fs::rename(&temporary, file)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&temporary);
        e.to_string()
    })
}

/// 원본 `writeRegistryState`: 뒷사본을 먼저 내고 앞사본을 바꾼다(바꾸는 사이에 멈춰도 복구가 두 사본을 합칠 수 있게).
fn write_registry_state(root: &Path, state: &State) -> Result<(), String> {
    let value = state_json(state);
    write_atomic_json(&root.join("state.backup.json"), &value)?;
    write_atomic_json(&root.join("state.json"), &value)
}

/// 원본 `loadControlSync`의 `{ version: 1, disabled, pinnedRevision }`.
fn control_json(disabled: bool, pinned: Option<u64>) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("version".into(), 1.into());
    out.insert("disabled".into(), disabled.into());
    if let Some(p) = pinned {
        out.insert("pinnedRevision".into(), p.into());
    }
    Value::Object(out)
}

/// 레지스트리 거래 잠금(`model-presets/transaction`, 원본 `withFileLock` 기본값) 안에서 돌린다.
fn with_registry_lock(agent_dir: &Path, operation: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let root = registry_root(agent_dir);
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let options = gjc_sdk_state::file_lock::FileLockOptions::default();
    gjc_sdk_state::file_lock::with_file_lock(&root.join("transaction"), &options, || operation(&root)).map_err(|e| e.to_string())?
}

/// 원본 `setModelPresetRegistryDisabled`.
pub fn set_disabled(agent_dir: &Path, disabled: bool) -> Result<(), String> {
    with_registry_lock(agent_dir, |root| {
        let (_, pinned) = load_control(agent_dir)?;
        write_atomic_json(&root.join("control.json"), &control_json(disabled, pinned))
    })
}

/// 원본 `setModelPresetRegistryPin`: 판을 주면 받아들인(철회되지 않은) 판에 고정하고, 없으면 고정을 풀며 가장 높은 철회되지 않은 판을 활성으로 한다.
pub fn set_pin(agent_dir: &Path, revision: Option<u64>) -> Result<(), String> {
    set_pin_with_keys(agent_dir, revision, &builtin_trusted_keys())
}

fn set_pin_with_keys(agent_dir: &Path, revision: Option<u64>, keys: &[TrustedKey]) -> Result<(), String> {
    with_registry_lock(agent_dir, |root| {
        let v = Verifier { keys, memo: Mutex::new(HashMap::new()) };
        let mut state = read_state(agent_dir, &v)?;
        match revision {
            None => {
                let highest = state.history.iter().filter(|g| !g.revoked).map(|g| g.revision()).max().unwrap_or(0);
                state.active_revision = (highest > 0).then_some(highest);
                js_slot(&mut state.raw, "activeRevision");
            }
            Some(r) => match state.history.iter().find(|g| g.revision() == r) {
                None => return fail(format!("Cannot pin unaccepted registry revision {r}.")),
                Some(g) if g.revoked => return fail(format!("Cannot pin revoked registry revision {r}.")),
                Some(_) => {}
            },
        }
        let (disabled, _) = load_control(agent_dir)?;
        write_registry_state(root, &state)?;
        write_atomic_json(&root.join("control.json"), &control_json(disabled, revision))
    })
}

/// 원본 `rollbackModelPresetRegistry`: 받아들인 판으로 활성을 옮기고(판을 안 주면 지금 활성보다 낮은 철회되지 않은 판 가운데 가장 높은 것) 고정을 푼다.
pub fn rollback(agent_dir: &Path, revision: Option<u64>) -> Result<(), String> {
    rollback_with_keys(agent_dir, revision, &builtin_trusted_keys())
}

fn rollback_with_keys(agent_dir: &Path, revision: Option<u64>, keys: &[TrustedKey]) -> Result<(), String> {
    with_registry_lock(agent_dir, |root| {
        let v = Verifier { keys, memo: Mutex::new(HashMap::new()) };
        let mut state = read_state(agent_dir, &v)?;
        let (disabled, pinned) = load_control(agent_dir)?;
        let pinned_revoked = pinned.and_then(|p| state.history.iter().find(|g| g.revision() == p)).is_some_and(|g| g.revoked);
        let active = if pinned_revoked { state.active_revision } else { pinned.or(state.active_revision) };
        let target = revision.or_else(|| state.history.iter().filter(|g| !g.revoked).map(|g| g.revision()).filter(|c| active.is_none_or(|a| *c < a)).max());
        let Some(target) = target else { return fail("Registry accepted history has no previous revision.") };
        let Some(generation) = state.history.iter().find(|g| g.revision() == target).cloned() else {
            return fail(format!("Registry revision {target} is not in accepted history."));
        };
        v.validate(&generation, false)?;
        // `{ ...state, activeRevision: revision, lastError: undefined }`.
        state.active_revision = Some(target);
        state.last_error = None;
        js_slot(&mut state.raw, "activeRevision");
        js_slot(&mut state.raw, "lastError");
        write_registry_state(root, &state)?;
        write_atomic_json(&root.join("control.json"), &control_json(disabled, None))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gjcn-presets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("model-presets")).unwrap();
        dir
    }

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join("model-presets").join(name), text).unwrap();
    }

    #[test]
    fn 파일이_없으면_빈_레지스트리이고_오류가_없다() {
        let dir = agent_dir("absent");
        let a = load_with_keys(&dir, &builtin_trusted_keys());
        assert!(a.error.is_none() && a.presets.is_empty() && a.profiles.is_empty() && !a.disabled);
        assert_eq!(status(&dir)["cacheHealth"], "empty");
    }

    #[test]
    fn 읽을_수_없는_주_사본은_닫힌_채_실패한다() {
        let dir = agent_dir("corrupt");
        write(&dir, "state.json", "{\"version\":1,\"hist");
        let a = load_with_keys(&dir, &builtin_trusted_keys());
        assert_eq!(a.error.as_deref(), Some("Registry primary cache state is unreadable."));
        assert!(a.presets.is_empty());
        let st = status(&dir);
        assert_eq!(st["cacheHealth"], "corrupt");
        assert_eq!(st["source"], "embedded");
    }

    #[test]
    fn 심볼릭_링크_사본은_받지_않는다() {
        let dir = agent_dir("symlink");
        let target = dir.join("real.json");
        std::fs::write(&target, "{\"version\":1,\"history\":[]}").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("model-presets/state.json")).unwrap();
        let a = load_with_keys(&dir, &builtin_trusted_keys());
        assert!(a.error.is_some());
    }

    #[test]
    fn 제어_파일이_끄면_비어_있고_판이_틀리면_실패한다() {
        let dir = agent_dir("control");
        write(&dir, "control.json", "{\"version\":1,\"disabled\":true,\"pinnedRevision\":3}");
        let a = load_with_keys(&dir, &builtin_trusted_keys());
        assert!(a.disabled && a.error.is_none() && a.pinned_revision == Some(3));
        write(&dir, "control.json", "{\"version\":2,\"disabled\":false}");
        let a = load_with_keys(&dir, &builtin_trusted_keys());
        assert_eq!(a.error.as_deref(), Some("Registry control version is invalid."));
        write(&dir, "control.json", "{\"version\":1,\"disabled\":false,\"pinnedRevision\":0}");
        assert_eq!(load_with_keys(&dir, &builtin_trusted_keys()).error.as_deref(), Some("Registry pin is invalid."));
    }

    #[test]
    fn 빈_상태의_실패_진단은_다듬어_보인다() {
        let dir = agent_dir("failure");
        write(&dir, "failure.json", "{\"version\":1,\"lastError\":\"Registry fetch failed token=abc https://x.y/z\"}");
        let st = status(&dir);
        assert_eq!(st["lastError"], "Registry fetch failed token=<redacted> <registry-url>");
        write(&dir, "failure.json", "{\"version\":1,\"lastError\":\"socket hang up\"}");
        assert_eq!(status(&dir)["lastError"], "Registry refresh failed.");
    }

    #[test]
    fn 사람용_상태는_원본_줄_차례다() {
        let dir = agent_dir("human");
        let text = human_status(&status(&dir));
        assert_eq!(
            text,
            "source: embedded\ncache: empty\ncontract: 1.0.0\nactive revision: none\nhighest seen revision: none\npinned revision: none\ndisabled: no\nprofiles: 0\nmodel presets: 0\nhistory: none\n"
        );
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join("model-presets").join(name)).unwrap()
    }

    #[test]
    fn 끄기와_켜기는_고정을_지키고_제어_파일만_쓴다() {
        let dir = agent_dir("disable");
        write(&dir, "control.json", "{\"version\":1,\"disabled\":false,\"pinnedRevision\":3}");
        set_disabled(&dir, true).unwrap();
        assert_eq!(read(&dir, "control.json"), "{\"version\":1,\"disabled\":true,\"pinnedRevision\":3}\n");
        set_disabled(&dir, false).unwrap();
        assert_eq!(read(&dir, "control.json"), "{\"version\":1,\"disabled\":false,\"pinnedRevision\":3}\n");
        let mut left: Vec<_> = std::fs::read_dir(dir.join("model-presets")).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["control.json"], "임시 파일과 잠금이 남지 않는다");
    }

    #[test]
    fn 받지_않은_판은_고정도_되돌리기도_못하고_아무것도_안_쓴다() {
        let dir = agent_dir("reject");
        write(&dir, "control.json", "{\"version\":1,\"disabled\":true,\"pinnedRevision\":3}");
        assert_eq!(set_pin(&dir, Some(3)).unwrap_err(), "Cannot pin unaccepted registry revision 3.");
        assert_eq!(rollback(&dir, Some(2)).unwrap_err(), "Registry revision 2 is not in accepted history.");
        assert_eq!(rollback(&dir, None).unwrap_err(), "Registry accepted history has no previous revision.");
        assert!(!dir.join("model-presets/state.json").exists());
        assert_eq!(read(&dir, "control.json"), "{\"version\":1,\"disabled\":true,\"pinnedRevision\":3}");
    }

    #[test]
    fn 고정_풀기는_두_사본을_쓰고_모르는_칸과_차례를_지킨다() {
        let dir = agent_dir("unpin");
        set_pin(&dir, None).unwrap();
        assert_eq!(read(&dir, "state.json"), "{\"version\":1,\"history\":[]}\n");
        assert_eq!(read(&dir, "state.backup.json"), "{\"version\":1,\"history\":[]}\n");
        assert_eq!(read(&dir, "control.json"), "{\"version\":1,\"disabled\":false}\n");
        std::fs::remove_file(dir.join("model-presets/state.backup.json")).unwrap();
        write(&dir, "state.json", r#"{"zeta":1,"version":1,"history":[],"lastError":"socket hang up","lastCheckedAt":"2026-01-01T00:00:00.000Z"}"#);
        set_pin(&dir, None).unwrap();
        let expected = "{\"zeta\":1,\"version\":1,\"history\":[],\"lastError\":\"Registry refresh failed.\",\"lastCheckedAt\":\"2026-01-01T00:00:00.000Z\"}\n";
        assert_eq!(read(&dir, "state.json"), expected);
        assert_eq!(read(&dir, "state.backup.json"), expected);
    }

    fn signed_state_fixture(presets_list: Vec<Value>, profiles_list: Vec<Value>) -> (String, TrustedKey) {
        use base64::Engine;
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let seed = [7u8; 32];
        let kp = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let mut pub_bytes = [0u8; 32];
        pub_bytes.copy_from_slice(kp.public_key().as_ref());
        let key = TrustedKey {
            key_id: "test-root-2026-01".into(),
            public_key: pub_bytes,
            valid_from: "2026-01-01T00:00:00.000Z".into(),
            revoked_at: None,
        };
        let presets_doc = serde_json::json!({
            "schemaVersion": "1.0.0",
            "revision": "00000001",
            "presets": presets_list,
        });
        let profiles_doc = serde_json::json!({
            "schemaVersion": "1.0.0",
            "revision": "00000001",
            "dynamicProviders": [],
            "profiles": profiles_list,
        });
        let presets_bytes = canonical_json(&presets_doc);
        let profiles_bytes = canonical_json(&profiles_doc);
        let contents = serde_json::json!({
            "presets": {
                "path": "revisions/00000001/presets.json",
                "sha256": sha256_hex(presets_bytes.as_bytes()),
                "bytes": presets_bytes.len(),
                "count": presets_doc["presets"].as_array().unwrap().len(),
            },
            "profiles": {
                "path": "revisions/00000001/profiles.json",
                "sha256": sha256_hex(profiles_bytes.as_bytes()),
                "bytes": profiles_bytes.len(),
                "count": profiles_doc["profiles"].as_array().unwrap().len(),
            },
        });
        let compatibility = serde_json::json!({
            "consumerContract": { "minVersion": "1.0.0", "maxVersion": "1.0.0" }
        });
        let provenance = serde_json::json!({
            "sourceRepository": SOURCE_REPOSITORY,
            "sourceRevision": "0123456789abcdef0123456789abcdef01234567",
            "sourcePaths": ["packages/ai/src/models.json"],
            "generatedBy": "test-suite",
            "generatedAt": "2026-06-01T00:00:00.000Z",
        });
        let snapshot_doc = serde_json::json!({
            "schemaVersion": "1.0.0",
            "registryRevision": 1,
            "revision": "00000001",
            "compatibility": compatibility,
            "provenance": provenance,
            "contents": contents,
        });
        let snapshot_bytes = canonical_json(&snapshot_doc);
        let signed = serde_json::json!({
            "registryRevision": 1,
            "revision": "00000001",
            "publishedAt": "2026-06-01T00:00:00.000Z",
            "compatibility": compatibility,
            "snapshot": {
                "path": "revisions/00000001/snapshot.json",
                "sha256": sha256_hex(snapshot_bytes.as_bytes()),
                "bytes": snapshot_bytes.len(),
                "count": 1,
            },
            "contents": contents,
            "provenance": provenance,
        });
        let sig = kp.sign(canonical_json(&signed).as_bytes());
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());
        let manifest = serde_json::json!({
            "schemaVersion": "1.0.0",
            "signed": signed,
            "signature": {
                "algorithm": "Ed25519",
                "keyId": key.key_id,
                "value": sig_b64,
            }
        });
        let manifest_sha256 = sha256_hex(canonical_json(&manifest).as_bytes());
        let state = serde_json::json!({
            "version": 1,
            "activeRevision": 1,
            "highestSeenRevision": 1,
            "highestSeenManifestSha256": manifest_sha256,
            "history": [{
                "manifest": manifest,
                "snapshot": snapshot_doc,
                "profiles": profiles_doc,
                "presets": presets_doc,
                "manifestSha256": manifest_sha256,
                "acceptedAt": "2026-06-01T00:00:00.000Z",
                "retainedProfiles": [],
                "retainedPresets": [],
                "retainedDynamicProviders": [],
                "revoked": false,
            }],
        });
        (serde_json::to_string(&state).unwrap(), key)
    }

    #[test]
    fn unsupported_preset_api_verifies_and_projects_out_at_runtime() {
        let presets = vec![
            serde_json::json!({
                "id": "good-model",
                "provider": "openai",
                "name": "Good Model",
                "api": "openai-responses",
                "reasoning": false,
                "input": ["text"],
                "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 128000,
                "maxTokens": 8192
            }),
            serde_json::json!({
                "id": "legacy-cli-model",
                "provider": "google-legacy",
                "name": "Legacy CLI",
                "api": "google-gemini-cli",
                "reasoning": false,
                "input": ["text"],
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 128000,
                "maxTokens": 8192
            }),
        ];
        let profiles = vec![
            serde_json::json!({
                "id": "kept-profile",
                "displayName": "Kept",
                "providerGroup": "openai",
                "requiredProviders": ["openai"],
                "roleBindings": { "default": ["google-legacy/legacy-cli-model", "openai/good-model"] }
            }),
            serde_json::json!({
                "id": "dropped-profile",
                "displayName": "Dropped",
                "providerGroup": "google-legacy",
                "requiredProviders": ["google-legacy"],
                "roleBindings": { "default": "google-legacy/legacy-cli-model" }
            }),
        ];
        let (state_json, key) = signed_state_fixture(presets, profiles);
        let dir = agent_dir("unsupported-api");
        write(&dir, "state.json", &state_json);
        write(&dir, "state.backup.json", &state_json);
        let accepted = load_with_keys(&dir, std::slice::from_ref(&key));
        assert_eq!(accepted.error, None);
        assert_eq!(accepted.presets.len(), 1, "unsupported api row is filtered at projection");
        assert_eq!(accepted.presets[0]["id"], "good-model");
        assert_eq!(accepted.profiles.len(), 1, "profile referencing only dropped preset is omitted");
        assert_eq!(accepted.profiles[0]["id"], "kept-profile");
        // Status still reports full verified document counts.
        let st = status_with_keys(&dir, std::slice::from_ref(&key));
        assert_eq!(st["cacheHealth"], "valid");
        assert_eq!(st["presetCount"], 2);
        assert_eq!(st["profileCount"], 2);
    }

    #[test]
    fn unreadable_primary_serves_verified_backup_and_quarantines_when_both_corrupt() {
        let presets = vec![serde_json::json!({
            "id": "good-model",
            "provider": "openai",
            "name": "Good Model",
            "api": "openai-responses",
            "reasoning": false,
            "input": ["text"],
            "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 128000,
            "maxTokens": 8192
        })];
        let (state_json, key) = signed_state_fixture(presets, vec![]);
        let dir = agent_dir("backup-fallback");
        write(&dir, "state.json", "{not-json");
        write(&dir, "state.backup.json", &state_json);

        // Read-only load serves the verified backup.
        let accepted = load_with_keys(&dir, std::slice::from_ref(&key));
        assert_eq!(accepted.error, None);
        assert_eq!(accepted.presets.len(), 1);

        // Status serves backup data while surfacing corrupt primary diagnostic.
        let st = status_with_keys(&dir, std::slice::from_ref(&key));
        assert_eq!(st["source"], "registry");
        assert_eq!(st["cacheHealth"], "corrupt");
        assert_eq!(st["lastError"], "Registry primary cache state is unreadable.");

        // Mutating commands remain fail-closed when primary is unreadable.
        assert_eq!(
            set_pin_with_keys(&dir, Some(1), std::slice::from_ref(&key)).unwrap_err(),
            "Registry primary cache state is unreadable."
        );

        // Quarantine refuses while backup parses cleanly (protects anti-rollback floor).
        assert!(!quarantine_unreadable_state_copies(&dir).unwrap());
        assert!(dir.join("model-presets/state.json").exists());

        // When BOTH copies fail to parse, quarantine renames both out of the way.
        write(&dir, "state.backup.json", "{also-corrupt");
        assert!(quarantine_unreadable_state_copies_with_suffix(&dir, ".unreadable-test").unwrap());
        assert!(!dir.join("model-presets/state.json").exists());
        assert!(!dir.join("model-presets/state.backup.json").exists());
        assert!(dir.join("model-presets/state.json.unreadable-test").exists());
        assert!(dir.join("model-presets/state.backup.json.unreadable-test").exists());
    }

    /// 운영 사본에서 실제 수락 상태를 검증한다: `GJC_PRESET_PROBE_DIR=<agentDir> cargo test … real_state -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_state() {
        let dir = std::env::var("GJC_PRESET_PROBE_DIR").expect("GJC_PRESET_PROBE_DIR");
        let t = std::time::Instant::now();
        let a = load_with_keys(Path::new(&dir), &builtin_trusted_keys());
        eprintln!("elapsed={:?} error={:?} revision={:?} profiles={} presets={} dynamic={:?}", t.elapsed(), a.error, a.revision, a.profiles.len(), a.presets.len(), a.dynamic_providers);
        assert!(a.error.is_none());
    }
}

#[cfg(test)]
mod perf {
    use super::*;
    #[test]
    #[ignore]
    fn real_state_breakdown() {
        let dir = std::env::var("GJC_PRESET_PROBE_DIR").expect("GJC_PRESET_PROBE_DIR");
        let bytes = std::fs::read(Path::new(&dir).join("model-presets/state.json")).unwrap();
        let t = std::time::Instant::now();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        eprintln!("parse {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let s = parse_state(&v).unwrap();
        eprintln!("schema {:?}", t.elapsed());
        let g = &s.history[0];
        let t = std::time::Instant::now();
        let c = canonical_json(&g.presets);
        eprintln!("canonical presets {:?} len {}", t.elapsed(), c.len());
        let t = std::time::Instant::now();
        sha256_hex(c.as_bytes());
        eprintln!("sha {:?}", t.elapsed());
        let t = std::time::Instant::now();
        assert_safe_document(&g.presets, "$").unwrap();
        eprintln!("safe {:?}", t.elapsed());
        let t = std::time::Instant::now();
        assert_identity_policy(None, None, Some(arr(&g.presets["presets"]))).unwrap();
        eprintln!("identity {:?}", t.elapsed());
        let t = std::time::Instant::now();
        validate_generation_uncached(g, &builtin_trusted_keys(), false).unwrap();
        eprintln!("whole gen {:?}", t.elapsed());
        let keys = builtin_trusted_keys();
        let v = Verifier { keys: &keys, memo: Mutex::new(HashMap::new()) };
        let t = std::time::Instant::now();
        let st = read_state(Path::new(&dir), &v).unwrap();
        eprintln!("read_state {:?}", t.elapsed());
        let t = std::time::Instant::now();
        accepted_from_state(st, None, &v).unwrap();
        eprintln!("accepted {:?}", t.elapsed());
        let t = std::time::Instant::now();
        fingerprint(Path::new(&dir));
        eprintln!("fingerprint {:?}", t.elapsed());
        let t = std::time::Instant::now();
        load_accepted(Path::new(&dir));
        eprintln!("load_accepted {:?}", t.elapsed());
    }
}

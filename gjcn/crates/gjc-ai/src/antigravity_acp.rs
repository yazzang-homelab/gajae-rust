//! Antigravity CLI (`agy`) 프로바이더 — 공식 ACP(Agent Client Protocol) 클라이언트 및
//! Inverted MCP Tool-Yield ACP Bridge (원본 `packages/ai/src/providers/antigravity-acp.ts`, #8171).
//!
//! 두 가지 모드를 지원한다:
//! 1. `"bridge"` (기본값 — Inverted MCP Tool-Yield ACP Bridge):
//!    - 격리된 임시 작업 공간(`0700`, `.agents/agents/gjc-bridge/agent.md`에 `tools: []`)에서
//!      `agy acp --process-per-session --include-default-customizations=false --agent gjc-bridge`를 띄운다.
//!    - `context.tools`가 비어 있지 않으면 프로세스 내 루프백 HTTP MCP 서버(`127.0.0.1:0`, 256-bit 경로 토큰 + Bearer 검증)를 열어
//!      GJC 도구를 노출하고 `_meta.antigravity.systemPrompt.append`로 시스템 프롬프트·실제 `cwd`·인라인 스키마를 전달한다.
//!    - `agy`가 MCP `tools/call`을 호출하면 HTTP 응답을 보류하고 짧은 병합 창(`tool_coalesce_ms`, 기본 15ms) 뒤
//!      진짜 GJC `ToolCall` (`stopReason: "toolUse"`, `provider_resolved: false`)을 내어 턴을 양보한다.
//!    - 다음 `stream_antigravity_acp` 호출이 해당 `ToolResult`와 함께 돌아오면 보류 중인 HTTP 응답을 깨워
//!      진행 중인 `session/prompt`와 KV 캐시를 그대로 이어 간다.
//! 2. `"agent"` (`GJC_AGY_MODE=agent` 또는 `antigravity_acp.mode = Agent`):
//!    - 실제 작업 디렉터리에서 표준 `agy acp`를 실행하고 원격 도구 호출에 `provider_resolved = true`를 표시하며
//!      유지보수 호출(`maintenance_call`)을 거절한다.

use futures::Stream;
use gjc_core::{
    AntigravityAcpMode, AntigravityAcpPermissionMode, Api, AssistantContent, AssistantMessage,
    AssistantMessageEvent as E, Cancel, Context, DoneReason, Effort, ErrorReason, Message, Model, ModelCost,
    StopReason, StreamOptions, TextContent, ThinkingConfig, ThinkingContent, ToolCall, ToolResultMessage, ToolSpec,
    Usage, UserContent, UserContentBlock,
};
use regex::Regex;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const AGY_ACP_CLI_ENV: &str = "GJC_AGY_CLI_PATH";
pub const AGY_ACP_MODE_ENV: &str = "GJC_AGY_MODE";
pub const AGY_ACP_PERMISSION_MODE_ENV: &str = "GJC_AGY_PERMISSION_MODE";
pub const AGY_ACP_DEFAULT_CLI: &str = "agy";
pub const AGY_ACP_BASE_URL: &str = "acp://agy-cli";
pub const AGY_ACP_NEON_CONTEXT_WINDOW: u64 = 524_288;
pub const AGY_ACP_DEFAULT_CONTEXT_WINDOW: u64 = 1_048_576;
pub const AGY_ACP_FALLBACK_CONTEXT_WINDOW: u64 = 200_000;
pub const AGY_ACP_MAX_TOKENS: u64 = 64_000;

const AGY_ACP_CLIENT_NAME: &str = "gajae-code";
const AGY_BRIDGE_AGENT_NAME: &str = "gjc-bridge";
const AGY_BRIDGE_MCP_SERVER_NAME: &str = "gjc";
const ACP_AUTH_REQUIRED_CODE: i64 = -32000;
const ACP_TOOL_ARGUMENT_MAX_BYTES: usize = 16 * 1024;
const AGY_ACP_STDERR_TAIL_BYTES: usize = 4 * 1024;
const AGY_ACP_CANCEL_RPC_TIMEOUT_MS: u64 = 250;
const AGY_ACP_CLOSE_SESSION_TIMEOUT_MS: u64 = 250;
const DEFAULT_TOOL_COALESCE_MS: u64 = 15;
const INLINE_TOOL_SCHEMA_MAX_BYTES: usize = 48 * 1024;
const REPLAY_TEXT_SEGMENT_MAX_CHARS: usize = 8_000;

const AGY_ACP_INSTALL_HINT: &str = "Install Antigravity CLI (https://antigravity.google) and sign in via `agy` or `agy acp --login`, or point GJC_AGY_CLI_PATH at the executable.";

const KNOWN_EFFORT_SUFFIXES: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh, Effort::Max];

fn effort_rank(e: Effort) -> u8 {
    match e {
        Effort::Minimal => 0,
        Effort::Low => 1,
        Effort::Medium => 2,
        Effort::High => 3,
        Effort::Xhigh => 4,
        Effort::Max => 5,
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (exported for tests & Wave 2 callers)
// ---------------------------------------------------------------------------

/// 신뢰된 환경 또는 명시 설정에서 `agy` 실행 경로를 해석한다.
pub fn resolve_cli_path(configured: Option<&str>, env: Option<&HashMap<String, String>>) -> String {
    if let Some(s) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    let from_env = match env {
        Some(m) => m.get(AGY_ACP_CLI_ENV).cloned(),
        None => gjc_core::startup_env::credential_var(AGY_ACP_CLI_ENV),
    };
    from_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(AGY_ACP_DEFAULT_CLI)
        .to_string()
}

/// `"bridge"`(기본) vs `"agent"` 모드 해석.
pub fn resolve_mode(configured: Option<AntigravityAcpMode>, env: Option<&HashMap<String, String>>) -> AntigravityAcpMode {
    if let Some(m) = configured {
        return m;
    }
    let from_env = match env {
        Some(m) => m.get(AGY_ACP_MODE_ENV).cloned(),
        None => gjc_core::startup_env::credential_var(AGY_ACP_MODE_ENV),
    };
    if from_env.as_deref().is_some_and(|v| v.trim().eq_ignore_ascii_case("agent")) {
        AntigravityAcpMode::Agent
    } else {
        AntigravityAcpMode::Bridge
    }
}

/// 권한 응답 정책 해석(`allow` 외 비어 있지 않은 값은 fail-closed `deny`).
pub fn resolve_permission_mode(
    configured: Option<AntigravityAcpPermissionMode>,
    env: Option<&HashMap<String, String>>,
) -> AntigravityAcpPermissionMode {
    if let Some(m) = configured {
        return m;
    }
    let from_env = match env {
        Some(m) => m.get(AGY_ACP_PERMISSION_MODE_ENV).cloned(),
        None => gjc_core::startup_env::credential_var(AGY_ACP_PERMISSION_MODE_ENV),
    };
    match from_env.as_deref().map(str::trim) {
        None | Some("") => AntigravityAcpPermissionMode::Allow,
        Some(v) if v.eq_ignore_ascii_case("allow") => AntigravityAcpPermissionMode::Allow,
        Some(_) => AntigravityAcpPermissionMode::Deny,
    }
}

/// 원본 `modelSupportsMaintenanceCalls`: `antigravity-acp`의 `agent` 모드에서는 유지보수 호출을 지원하지 않는다.
pub fn model_supports_maintenance_calls(model: &Model) -> bool {
    !(model.api == Api::AntigravityAcp && resolve_mode(None, None) == AntigravityAcpMode::Agent)
}

/// 원본 `agyAcpDisplayToolName`: ACP tool kind를 agent 모드 표시 도구 이름으로 매핑한다.
pub fn display_tool_name(kind: Option<&str>, name: Option<&str>) -> String {
    match kind {
        Some("read") => "read".into(),
        Some("edit") => "edit".into(),
        Some("delete") => "delete".into(),
        Some("move") => "move".into(),
        Some("search") => "grep".into(),
        Some("execute") => "bash".into(),
        Some("think") => "think".into(),
        Some("fetch") => "fetch".into(),
        Some("switch_mode") => "switch_mode".into(),
        _ => name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("tool")
            .to_string(),
    }
}

/// 원본 `agyAcpToolArguments`: 16 KiB 상한으로 안전 복사.
pub fn tool_arguments(raw_input: Option<&Value>) -> Map<String, Value> {
    let Some(raw) = raw_input else { return Map::new() };
    if raw.is_null() {
        return Map::new();
    }
    let Some(obj) = raw.as_object() else {
        let mut m = Map::new();
        m.insert("value".into(), raw.clone());
        return m;
    };
    match serde_json::to_string(obj) {
        Ok(s) if s.len() <= ACP_TOOL_ARGUMENT_MAX_BYTES => obj.clone(),
        Ok(_) => {
            let mut m = Map::new();
            m.insert("truncated".into(), Value::Bool(true));
            m
        }
        Err(_) => Map::new(),
    }
}

/// 원본 `agyAcpStopReason`.
pub fn map_stop_reason(stop_reason: &str) -> StopReason {
    match stop_reason {
        "max_tokens" | "max_turn_requests" => StopReason::Length,
        "cancelled" => StopReason::Aborted,
        _ => StopReason::Stop,
    }
}

/// ACP select 옵션(단일 또는 그룹)을 `(id, name)` 목록으로 평탄화한다.
pub fn select_options(options_val: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(arr) = options_val.as_array() else { return out };
    for cand in arr {
        if let Some(group_opts) = cand.get("options").and_then(Value::as_array)
            && cand.get("group").is_some()
        {
            for g in group_opts {
                if let Some(id) = g.get("value").and_then(Value::as_str) {
                    let name = g.get("name").and_then(Value::as_str).unwrap_or(id);
                    out.push((id.to_string(), name.to_string()));
                }
            }
            continue;
        }
        if let Some(id) = cand.get("value").and_then(Value::as_str) {
            let name = cand.get("name").and_then(Value::as_str).unwrap_or(id);
            out.push((id.to_string(), name.to_string()));
        }
    }
    out
}

/// 권한 요청 옵션 선택(원본 `agyAcpSelectPermissionOption`).
pub fn select_permission_option(options: &[Value], mode: AntigravityAcpPermissionMode) -> Option<String> {
    let preferred: &[&str] = match mode {
        AntigravityAcpPermissionMode::Allow => &["allow_once"],
        AntigravityAcpPermissionMode::Deny => &["reject_once", "reject_always"],
    };
    for kind in preferred {
        if let Some(found) = options.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(*kind))
            && let Some(opt_id) = found.get("optionId").and_then(Value::as_str)
        {
            return Some(opt_id.to_string());
        }
    }
    None
}

/// 요청한 추론 강도를 세션의 `thought_level` 옵션에 매핑(원본 `agyAcpMapThinkingToOption`).
pub fn map_thinking_to_option(requested: Option<Effort>, offered: &[(String, String)]) -> Option<String> {
    let requested = requested?;
    if offered.is_empty() {
        return None;
    }
    let req_str = requested.as_str();
    if let Some((id, _)) = offered.iter().find(|(id, _)| id == req_str) {
        return Some(id.clone());
    }
    let target_rank = effort_rank(requested);
    let mut best_lower: Option<(&str, u8)> = None;
    let mut lowest_overall: Option<(&str, u8)> = None;
    for (id, _) in offered {
        let Some(eff) = Effort::parse(id) else { continue };
        let rank = effort_rank(eff);
        if lowest_overall.is_none_or(|(_, r)| rank < r) {
            lowest_overall = Some((id.as_str(), rank));
        }
        if rank <= target_rank && best_lower.is_none_or(|(_, r)| rank > r) {
            best_lower = Some((id.as_str(), rank));
        }
    }
    best_lower
        .or(lowest_overall)
        .map(|(id, _)| id.to_string())
        .or_else(|| offered.first().map(|(id, _)| id.clone()))
}

/// 원본 `agyAcpDefaultContextWindow`.
pub fn default_context_window(model_id: &str) -> u64 {
    let norm = model_id.trim().to_ascii_lowercase();
    if norm == "gemini-4-neon" || norm.starts_with("gemini-4-neon-") || norm == "gemini-pro-orchestrator-neon" {
        return AGY_ACP_NEON_CONTEXT_WINDOW;
    }
    if norm.starts_with("gemini") {
        AGY_ACP_DEFAULT_CONTEXT_WINDOW
    } else {
        AGY_ACP_FALLBACK_CONTEXT_WINDOW
    }
}

fn normalize_reliable_context_size(v: Option<&Value>) -> Option<u64> {
    let n = v?.as_u64()?;
    (4_096..=10_000_000).contains(&n).then_some(n)
}

fn extract_cli_context_window(record: &Value) -> Option<u64> {
    let obj = record.as_object()?;
    let mut containers: Vec<&Map<String, Value>> = vec![obj];
    if let Some(meta) = obj.get("_meta").and_then(Value::as_object) {
        containers.push(meta);
        if let Some(ag) = meta.get("antigravity").and_then(Value::as_object) {
            containers.push(ag);
        }
    }
    const KEYS: &[&str] = &[
        "contextWindow",
        "context_window",
        "contextLength",
        "context_length",
        "maxContextTokens",
        "max_context_tokens",
    ];
    for c in containers {
        for k in KEYS {
            if let Some(cw) = normalize_reliable_context_size(c.get(*k)) {
                return Some(cw);
            }
        }
    }
    None
}

/// `session/new` 응답에서 발견된 Antigravity 모델 항목.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAgyModelEntry {
    pub id: String,
    pub name: String,
    pub efforts: Vec<Effort>,
    pub context_window: u64,
}

/// 원본 `agyAcpExtractDiscoveredModels`.
pub fn extract_discovered_models(session_new_result: &Value) -> Vec<DiscoveredAgyModelEntry> {
    let config_options = session_new_result.get("configOptions").and_then(Value::as_array);
    let find_select = |cat: &str| {
        config_options.and_then(|arr| {
            arr.iter().find(|opt| {
                opt.get("type").and_then(Value::as_str) == Some("select")
                    && (opt.get("category").and_then(Value::as_str) == Some(cat)
                        || opt.get("id").and_then(Value::as_str) == Some(cat))
            })
        })
    };
    let model_config = find_select("model");
    let thought_config = find_select("thought_level");
    let available_variants = session_new_result
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let variant_ids: HashSet<String> = available_variants
        .iter()
        .filter_map(|v| v.get("modelId").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut global_efforts: Vec<Effort> = thought_config
        .and_then(|c| c.get("options"))
        .map(select_options)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, _)| Effort::parse(&id))
        .collect();
    global_efforts.sort_by_key(|e| effort_rank(*e));

    let mut model_option_by_id: HashMap<String, Value> = HashMap::new();
    if let Some(opts) = model_config.and_then(|c| c.get("options")).and_then(Value::as_array) {
        for cand in opts {
            if let Some(group_opts) = cand.get("options").and_then(Value::as_array)
                && cand.get("group").is_some()
            {
                for g in group_opts {
                    if let Some(val) = g.get("value").and_then(Value::as_str) {
                        model_option_by_id.insert(val.to_string(), g.clone());
                    }
                }
            } else if let Some(val) = cand.get("value").and_then(Value::as_str) {
                model_option_by_id.insert(val.to_string(), cand.clone());
            }
        }
    }

    let base_entries: Vec<(String, String)> = if let Some(mc) = model_config {
        mc.get("options").map(select_options).unwrap_or_default()
    } else {
        available_variants
            .iter()
            .filter_map(|v| {
                let id = v.get("modelId").and_then(Value::as_str)?;
                let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
                Some((id.to_string(), name.to_string()))
            })
            .collect()
    };

    let current_model_val = model_config.and_then(|c| c.get("currentValue")).and_then(Value::as_str);

    base_entries
        .into_iter()
        .map(|(id, name)| {
            let efforts = if !variant_ids.is_empty() {
                let mut e: Vec<Effort> = KNOWN_EFFORT_SUFFIXES
                    .iter()
                    .copied()
                    .filter(|s| variant_ids.contains(&format!("{id}-{}", s.as_str())))
                    .collect();
                if e.is_empty() && current_model_val == Some(id.as_str()) && !global_efforts.is_empty() {
                    e = global_efforts.clone();
                }
                e
            } else {
                global_efforts.clone()
            };
            let cli_variant_cw = available_variants
                .iter()
                .find(|v| v.get("modelId").and_then(Value::as_str) == Some(id.as_str()))
                .and_then(extract_cli_context_window)
                .or_else(|| {
                    let prefix = format!("{id}-");
                    available_variants.iter().find_map(|v| {
                        v.get("modelId")
                            .and_then(Value::as_str)
                            .is_some_and(|mid| mid.starts_with(&prefix))
                            .then(|| extract_cli_context_window(v))
                            .flatten()
                    })
                });
            let context_window = cli_variant_cw
                .or_else(|| model_option_by_id.get(&id).and_then(extract_cli_context_window))
                .unwrap_or_else(|| default_context_window(&id));
            DiscoveredAgyModelEntry { id, name, efforts, context_window }
        })
        .collect()
}

/// 사용자/개발자 메시지를 ACP `ContentBlock` 배열로 변환(원본 `agyAcpMessageBlocks`).
pub fn message_blocks(content: &UserContent, supports_images: bool) -> Vec<Value> {
    let mut blocks = Vec::new();
    match content {
        UserContent::Text(s) => {
            if !s.is_empty() {
                blocks.push(json!({ "type": "text", "text": s }));
            }
        }
        UserContent::Blocks(items) => {
            for item in items {
                match item {
                    UserContentBlock::Text(t) => {
                        if !t.text.is_empty() {
                            blocks.push(json!({ "type": "text", "text": t.text }));
                        }
                    }
                    UserContentBlock::Image(img) => {
                        if !supports_images {
                            blocks.push(json!({
                                "type": "text",
                                "text": format!("[image attachment omitted: this Antigravity ACP agent does not advertise image prompt support ({})]", img.mime_type)
                            }));
                        } else {
                            blocks.push(json!({
                                "type": "image",
                                "data": img.data,
                                "mimeType": img.mime_type
                            }));
                        }
                    }
                }
            }
        }
    }
    blocks
}

/// 가장 최근 사용자 메시지를 ACP `ContentBlock`으로 변환(원본 `agyAcpPromptBlocks`).
pub fn prompt_blocks(context: &Context, supports_images: bool) -> Vec<Value> {
    for msg in context.messages.iter().rev() {
        if let Message::User(u) = msg {
            return message_blocks(&u.content, supports_images);
        }
    }
    Vec::new()
}

/// 캐시된 ACP 브리지 식별 키(원본 `agyAcpBridgeIdentity`).
pub fn bridge_identity(
    conversation_id: Option<&str>,
    mode: AntigravityAcpMode,
    cwd: &str,
    argv: &[String],
    is_maintenance: bool,
) -> String {
    let mode_tag = if is_maintenance {
        "maint"
    } else {
        match mode {
            AntigravityAcpMode::Bridge => "bridge",
            AntigravityAcpMode::Agent => "agent",
        }
    };
    format!(
        "antigravity-acp:{}:{}:{}\0{}",
        conversation_id.unwrap_or("ephemeral"),
        mode_tag,
        cwd,
        argv.join("\0")
    )
}

/// ACP 실패 분류 결과(원본 `classifyAgyAcpError`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClassifiedAgyError {
    pub error_status: Option<u16>,
    pub transport_failure: Option<Value>,
}

/// 원본 `classifyAgyAcpError`: auth_required(-32000), quota, rate-limit, upstream 5xx 분류.
pub fn classify_error(rpc_code: Option<i64>, formatted_message: &str) -> ClassifiedAgyError {
    static QUOTA_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\bthird-party\s+quota\s+reached\b|\bquota[\s_-]*(?:reached|exceeded|exhausted)\b|\binsufficient_quota\b|\busage_limit_reached\b|resource_exhausted[^\n]*(?:quota|limit)|resource has been exhausted[^\n]*(?:quota|limit)").expect("정규식")
    });
    static RATE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:http(?:\s+status)?\s*429|code\s*429|status(?:[\s_-]+code)?[\s:=]+429|too many requests|rate[\s_-]*limit)\b").expect("정규식")
    });
    static UPSTREAM_5XX_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:http(?:\s+status)?|status(?:[\s_-]+code)?|code)[\s:=]+(5\d\d)\b").expect("정규식")
    });

    if rpc_code == Some(ACP_AUTH_REQUIRED_CODE) {
        return ClassifiedAgyError {
            error_status: Some(401),
            transport_failure: Some(json!({
                "kind": "transport",
                "status": 401,
                "providerCode": "authentication_error",
            })),
        };
    }

    let retry_after_ms = crate::bedrock::extract_retry_hint(None, Some(formatted_message)).map(|ms| ms.floor() as u64);
    let make_tf = |status: u16, code: Option<&str>| -> Value {
        let mut o = Map::new();
        o.insert("kind".into(), json!("transport"));
        o.insert("status".into(), json!(status));
        if let Some(c) = code {
            o.insert("providerCode".into(), json!(c));
        }
        if let Some(ms) = retry_after_ms {
            o.insert("headers".into(), json!({ "retry-after-ms": ms.to_string() }));
        }
        Value::Object(o)
    };

    if QUOTA_RE.is_match(formatted_message) {
        return ClassifiedAgyError {
            error_status: Some(429),
            transport_failure: Some(make_tf(429, Some("quota_exhausted"))),
        };
    }
    if RATE_RE.is_match(formatted_message) {
        return ClassifiedAgyError {
            error_status: Some(429),
            transport_failure: Some(make_tf(429, Some("rate_limit_exceeded"))),
        };
    }
    if let Some(caps) = UPSTREAM_5XX_RE.captures(formatted_message)
        && let Ok(status) = caps[1].parse::<u16>()
    {
        return ClassifiedAgyError {
            error_status: Some(status),
            transport_failure: Some(make_tf(status, None)),
        };
    }
    ClassifiedAgyError::default()
}

fn spawn_failure_message(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("enoent") || lower.contains("not found") || lower.contains("no such file") || lower.contains("eacces") || lower.contains("permission denied") {
        format!("{raw} {AGY_ACP_INSTALL_HINT}")
    } else {
        raw.to_string()
    }
}

// ---------------------------------------------------------------------------
// Schema & bridge prompt helpers
// ---------------------------------------------------------------------------

fn hash_text(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn serialize_system_prompt(parts: &[String]) -> String {
    parts.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join("\n\n")
}

#[derive(Debug, Clone)]
struct McpToolDescriptor {
    name: String,
    description: String,
    input_schema: Value,
}

fn normalize_tool_schema_for_mcp(tool: &ToolSpec) -> Value {
    if let Some(obj) = tool.parameters.as_object() {
        let mut cloned = obj.clone();
        if cloned.get("type").and_then(Value::as_str) == Some("object") && !cloned.contains_key("properties") {
            cloned.insert("properties".into(), json!({}));
        }
        return Value::Object(cloned);
    }
    json!({ "type": "object", "properties": {} })
}

fn compute_tools_signature(tools: Option<&[ToolSpec]>) -> (String, Vec<McpToolDescriptor>) {
    let Some(tools) = tools else { return ("none".into(), Vec::new()) };
    if tools.is_empty() {
        return ("none".into(), Vec::new());
    }
    let mcp_tools: Vec<McpToolDescriptor> = tools
        .iter()
        .map(|t| McpToolDescriptor {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: normalize_tool_schema_for_mcp(t),
        })
        .collect();
    let wire: Vec<Value> = mcp_tools
        .iter()
        .map(|t| json!({ "name": t.name, "description": t.description, "inputSchema": t.input_schema }))
        .collect();
    let hash = hash_text(&serde_json::to_string(&wire).unwrap_or_default());
    (hash, mcp_tools)
}

fn build_bridge_system_prompt_append(
    system_prompt: &[String],
    workspace_cwd: &str,
    mcp_tools: &[McpToolDescriptor],
) -> String {
    let mut sections = vec![format!(
        "You are serving as a model backend for Gajae Code (GJC). Real workspace CWD: {workspace_cwd}"
    )];
    if !mcp_tools.is_empty() {
        let mut lines = vec![
            format!("All GJC tools are provided through MCP server \"{AGY_BRIDGE_MCP_SERVER_NAME}\"."),
            format!("Invoke them directly via `call_mcp_tool` with ServerName=\"{AGY_BRIDGE_MCP_SERVER_NAME}\", ToolName=\"<tool name>\", and Arguments={{...}}."),
            "NEVER attempt to read schema JSON files on disk and NEVER call manage_task, list_resources, or read_resource.".to_string(),
            "Declared GJC tool schemas:".to_string(),
        ];
        let mut total_bytes = 0usize;
        for tool in mcp_tools {
            let schema_text = serde_json::to_string(&tool.input_schema).unwrap_or_else(|_| "{}".into());
            let desc: String = tool.description.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect();
            let line = format!("- `{}`: {desc} | inputSchema: {schema_text}", tool.name);
            if total_bytes + line.len() > INLINE_TOOL_SCHEMA_MAX_BYTES {
                lines.push(format!("- `{}`: {desc} (schema omitted for size; call via {AGY_BRIDGE_MCP_SERVER_NAME})", tool.name));
            } else {
                total_bytes += line.len();
                lines.push(line);
            }
        }
        sections.push(lines.join("\n"));
    } else {
        sections.push("No workspace tools are attached to this turn. Answer directly from the prompt without calling manage_task, list_resources, or read_resource.".into());
    }
    let user_sys = serialize_system_prompt(system_prompt);
    if !user_sys.is_empty() {
        sections.push(user_sys);
    }
    sections.join("\n\n")
}

fn semantic_message_fingerprint(msg: &Message) -> String {
    let payload = match msg {
        Message::User(u) => json!({ "role": "user", "content": u.content }),
        Message::Developer(d) => json!({ "role": "developer", "content": d.content }),
        Message::Assistant(a) => {
            let blocks: Vec<Value> = a
                .content
                .iter()
                .map(|b| match b {
                    AssistantContent::Text(t) => json!({ "type": "text", "text": t.text }),
                    AssistantContent::Thinking(t) => json!({ "type": "thinking", "thinking": t.thinking }),
                    AssistantContent::ToolCall(tc) => json!({ "type": "toolCall", "id": tc.id, "name": tc.name, "arguments": tc.arguments }),
                    AssistantContent::RedactedThinking { .. } => json!({ "type": "redactedThinking" }),
                })
                .collect();
            json!({ "role": "assistant", "stopReason": a.stop_reason, "content": blocks })
        }
        Message::ToolResult(t) => json!({
            "role": "toolResult",
            "toolCallId": t.tool_call_id,
            "toolName": t.tool_name,
            "isError": t.is_error,
            "content": t.content,
        }),
    };
    hash_text(&serde_json::to_string(&payload).unwrap_or_default())
}

fn truncate_replay_text(text: &str) -> String {
    if text.chars().count() <= REPLAY_TEXT_SEGMENT_MAX_CHARS {
        text.to_string()
    } else {
        let head: String = text.chars().take(REPLAY_TEXT_SEGMENT_MAX_CHARS).collect();
        format!("{head}\n[truncated]")
    }
}

fn format_message_for_replay(msg: &Message) -> String {
    match msg {
        Message::User(u) => {
            let text = match &u.content {
                UserContent::Text(s) => s.clone(),
                UserContent::Blocks(bs) => bs
                    .iter()
                    .map(|b| match b {
                        UserContentBlock::Text(t) => t.text.clone(),
                        UserContentBlock::Image(i) => format!("[image: {}]", i.mime_type),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            format!("[USER]\n{}", truncate_replay_text(&text))
        }
        Message::Developer(d) => {
            let text = match &d.content {
                UserContent::Text(s) => s.clone(),
                UserContent::Blocks(bs) => bs
                    .iter()
                    .map(|b| match b {
                        UserContentBlock::Text(t) => t.text.clone(),
                        UserContentBlock::Image(i) => format!("[image: {}]", i.mime_type),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            format!("[DEVELOPER]\n{}", truncate_replay_text(&text))
        }
        Message::Assistant(a) => {
            let mut parts = Vec::new();
            for b in &a.content {
                match b {
                    AssistantContent::Text(t) if !t.text.is_empty() => parts.push(t.text.clone()),
                    AssistantContent::ToolCall(tc) => {
                        parts.push(format!("[tool_call {}({})]", tc.name, serde_json::to_string(&tc.arguments).unwrap_or_default()));
                    }
                    _ => {}
                }
            }
            format!("[ASSISTANT]\n{}", truncate_replay_text(&parts.join("\n")))
        }
        Message::ToolResult(t) => {
            let parts: Vec<String> = t
                .content
                .iter()
                .map(|c| match c {
                    UserContentBlock::Text(tx) => tx.text.clone(),
                    UserContentBlock::Image(im) => format!("[image: {}]", im.mime_type),
                })
                .collect();
            let status = if t.is_error { "ERROR" } else { "OK" };
            format!("[TOOL_RESULT {} ({})]\n{}", t.tool_name, status, truncate_replay_text(&parts.join("\n")))
        }
    }
}

fn build_replay_prompt_blocks(messages: &[Message], supports_images: bool) -> Vec<Value> {
    let Some(last) = messages.last() else { return Vec::new() };
    let last_user_content = match last {
        Message::User(u) => Some(&u.content),
        Message::Developer(d) => Some(&d.content),
        _ => None,
    };
    if messages.len() == 1
        && let Some(uc) = last_user_content
    {
        return message_blocks(uc, supports_images);
    }
    if let Some(uc) = last_user_content {
        let prior: Vec<String> = messages[..messages.len() - 1]
            .iter()
            .map(format_message_for_replay)
            .filter(|s| !s.is_empty())
            .collect();
        let tail_blocks = message_blocks(uc, supports_images);
        if prior.is_empty() {
            return tail_blocks;
        }
        let mut out = vec![json!({
            "type": "text",
            "text": format!("<conversation_history>\n{}\n</conversation_history>\n\nCurrent turn:", prior.join("\n\n"))
        })];
        out.extend(tail_blocks);
        return out;
    }
    let full = messages.iter().map(format_message_for_replay).collect::<Vec<_>>().join("\n\n");
    if full.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "text", "text": format!("<conversation_history>\n{full}\n</conversation_history>") })]
    }
}

#[derive(Debug, Clone)]
struct McpToolCallResult {
    content: Vec<Value>,
    is_error: bool,
}

fn tool_result_to_mcp_result(msg: &ToolResultMessage) -> McpToolCallResult {
    let mut content: Vec<Value> = msg
        .content
        .iter()
        .map(|item| match item {
            UserContentBlock::Text(t) => json!({ "type": "text", "text": t.text }),
            UserContentBlock::Image(i) => json!({ "type": "image", "data": i.data, "mimeType": i.mime_type }),
        })
        .collect();
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": if msg.is_error { "Tool execution failed." } else { "OK" } }));
    }
    McpToolCallResult { content, is_error: msg.is_error }
}

// ---------------------------------------------------------------------------
// Isolated temp agent workspace (0700)
// ---------------------------------------------------------------------------

struct BridgeAgentWorkspace {
    dir: PathBuf,
    agent_md_path: PathBuf,
}

impl BridgeAgentWorkspace {
    fn create(mcp_url: Option<&str>) -> std::io::Result<Self> {
        let mut rand_bytes = [0u8; 8];
        let _ = SystemRandom::new().fill(&mut rand_bytes);
        let suffix: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("gjc-agy-bridge-{suffix}"));
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let agent_dir = dir.join(".agents").join("agents").join(AGY_BRIDGE_AGENT_NAME);
        std::fs::create_dir_all(&agent_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&agent_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let agent_md_path = agent_dir.join("agent.md");
        let ws = Self { dir, agent_md_path };
        ws.update_agent_config(mcp_url)?;
        Ok(ws)
    }

    fn update_agent_config(&self, mcp_url: Option<&str>) -> std::io::Result<()> {
        let mcp_section = mcp_url
            .map(|u| format!("mcpServers:\n  - name: {AGY_BRIDGE_MCP_SERVER_NAME}\n    url: {u}\n"))
            .unwrap_or_default();
        let body = format!(
            "---\n\
             name: {AGY_BRIDGE_AGENT_NAME}\n\
             description: Gajae Code (GJC) tool-bridged model session\n\
             tools: []\n\
             {mcp_section}\
             mainAgent: true\n\
             ---\n\
             You are acting as a model backend for Gajae Code (GJC). Follow the appended GJC instructions strictly.\n"
        );
        std::fs::write(&self.agent_md_path, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.agent_md_path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

impl Drop for BridgeAgentWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Loopback HTTP/1.1 JSON-RPC 2.0 MCP Server
// ---------------------------------------------------------------------------

struct IncomingMcpCall {
    name: String,
    args: Value,
    reply: oneshot::Sender<McpToolCallResult>,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct BridgeMcpServer {
    token: String,
    url: String,
    tools: Arc<Mutex<Vec<Value>>>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl BridgeMcpServer {
    async fn start(call_tx: mpsc::UnboundedSender<IncomingMcpCall>) -> std::io::Result<Self> {
        let mut raw = [0u8; 32];
        let _ = SystemRandom::new().fill(&mut raw);
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let expected_path = format!("/mcp/{token}");
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}{expected_path}");
        let tools: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let srv_tools = tools.clone();
        let srv_token = token.clone();
        let srv_path = expected_path.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let tools_c = srv_tools.clone();
                        let token_c = srv_token.clone();
                        let path_c = srv_path.clone();
                        let call_tx_c = call_tx.clone();
                        tokio::spawn(async move {
                            let _ = handle_mcp_http_connection(stream, &path_c, &token_c, tools_c, call_tx_c).await;
                        });
                    }
                }
            }
        });

        Ok(Self { token, url, tools, shutdown: Some(shutdown_tx) })
    }

    fn set_tools(&self, descriptors: &[McpToolDescriptor]) {
        let wire: Vec<Value> = descriptors
            .iter()
            .map(|t| json!({ "name": t.name, "description": t.description, "inputSchema": t.input_schema }))
            .collect();
        *self.tools.lock().unwrap_or_else(|e| e.into_inner()) = wire;
    }
}

impl Drop for BridgeMcpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn write_http_response(stream: &mut tokio::net::TcpStream, status: &str, body: Option<&[u8]>) -> std::io::Result<()> {
    let header = match body {
        Some(b) => format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            b.len()
        ),
        None => format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
    };
    stream.write_all(header.as_bytes()).await?;
    if let Some(b) = body {
        stream.write_all(b).await?;
    }
    stream.flush().await
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<Option<(String, String, BTreeMap<String, String>, Vec<u8>)>> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > 64 * 1024 {
            return Ok(None);
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut req_parts = req_line.split_whitespace();
    let method = req_parts.next().unwrap_or("").to_string();
    let target = req_parts.next().unwrap_or("").to_string();
    let path = target.split('?').next().unwrap_or("").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let mut body = raw[header_end + 4..].to_vec();
    if let Some(cl) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
        while body.len() < cl {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        body.truncate(cl);
    } else if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        // Decode basic HTTP/1.1 chunked body
        loop {
            if body.windows(5).any(|w| w == b"0\r\n\r\n") {
                break;
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        let mut decoded = Vec::new();
        let mut pos = 0usize;
        while pos < body.len() {
            let Some(rn) = body[pos..].windows(2).position(|w| w == b"\r\n") else { break };
            let size_str = String::from_utf8_lossy(&body[pos..pos + rn]);
            let size_hex = size_str.split(';').next().unwrap_or("").trim();
            let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else { break };
            pos += rn + 2;
            if chunk_len == 0 {
                break;
            }
            let end = (pos + chunk_len).min(body.len());
            decoded.extend_from_slice(&body[pos..end]);
            pos = (end + 2).min(body.len());
        }
        body = decoded;
    }
    Ok(Some((method, path, headers, body)))
}

async fn handle_mcp_http_connection(
    mut stream: tokio::net::TcpStream,
    expected_path: &str,
    token: &str,
    tools: Arc<Mutex<Vec<Value>>>,
    call_tx: mpsc::UnboundedSender<IncomingMcpCall>,
) -> std::io::Result<()> {
    let Some((method, path, headers, body)) = read_http_request(&mut stream).await? else {
        return Ok(());
    };
    if method != "POST" {
        return write_http_response(&mut stream, "405 Method Not Allowed", Some(b"\"Method Not Allowed\"")).await;
    }
    if !ct_eq(path.as_bytes(), expected_path.as_bytes()) {
        return write_http_response(&mut stream, "404 Not Found", Some(b"\"Not Found\"")).await;
    }
    if let Some(auth) = headers.get("authorization") {
        let expected_auth = format!("Bearer {token}");
        if !ct_eq(auth.as_bytes(), expected_auth.as_bytes()) {
            return write_http_response(&mut stream, "403 Forbidden", Some(b"\"Forbidden\"")).await;
        }
    }
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            let err = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } });
            return write_http_response(&mut stream, "400 Bad Request", Some(err.to_string().as_bytes())).await;
        }
    };
    let Some(id) = msg.get("id").cloned().filter(|v| !v.is_null()) else {
        return write_http_response(&mut stream, "202 Accepted", None).await;
    };
    let rpc_method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let resp_json = match rpc_method {
        "server/discover" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": AGY_BRIDGE_MCP_SERVER_NAME, "version": env!("CARGO_PKG_VERSION") }
            }
        }),
        "tools/list" => {
            let list = tools.lock().unwrap_or_else(|e| e.into_inner()).clone();
            json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": list } })
        }
        "tools/call" => {
            let params = msg.get("params");
            let name = params.and_then(|p| p.get("name")).and_then(Value::as_str).unwrap_or("").to_string();
            let args = params
                .and_then(|p| p.get("arguments"))
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (reply_tx, reply_rx) = oneshot::channel();
            if call_tx.send(IncomingMcpCall { name, args, reply: reply_tx }).is_err() {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": "Antigravity ACP turn is no longer active." }],
                        "isError": true
                    }
                })
            } else {
                match reply_rx.await {
                    Ok(res) => {
                        let mut r = Map::new();
                        r.insert("content".into(), Value::Array(res.content));
                        if res.is_error {
                            r.insert("isError".into(), Value::Bool(true));
                        }
                        json!({ "jsonrpc": "2.0", "id": id, "result": Value::Object(r) })
                    }
                    Err(_) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "Antigravity ACP session was reset." }],
                            "isError": true
                        }
                    }),
                }
            }
        }
        _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
    };
    write_http_response(&mut stream, "200 OK", Some(resp_json.to_string().as_bytes())).await
}

// ---------------------------------------------------------------------------
// ACP NDJSON Subprocess Transport
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn formatted(&self) -> String {
        fn extract_detail(data: &Value, depth: usize) -> Option<String> {
            if let Some(s) = data.as_str() {
                let t = s.trim();
                return (!t.is_empty()).then(|| t.to_string());
            }
            if depth >= 3 {
                return None;
            }
            let obj = data.as_object()?;
            for key in ["details", "detail", "message", "error", "reason"] {
                if let Some(v) = obj.get(key)
                    && let Some(found) = extract_detail(v, depth + 1)
                {
                    return Some(found);
                }
            }
            None
        }
        if let Some(detail) = self.data.as_ref().and_then(|d| extract_detail(d, 0))
            && !self.message.contains(&detail)
        {
            return if self.message.is_empty() {
                detail
            } else {
                format!("{}: {detail}", self.message)
            };
        }
        self.message.clone()
    }
}

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;
type SelectConfigOption = (String, String, Vec<(String, String)>);

struct AcpProcess {
    child: Child,
    stdin: Arc<AsyncMutex<ChildStdin>>,
    next_id: Arc<Mutex<u64>>,
    pending: PendingRpcMap,
    update_rx: mpsc::UnboundedReceiver<Value>,
    stderr_tail: Arc<Mutex<String>>,
    permission_mode: Arc<Mutex<AntigravityAcpPermissionMode>>,
}

impl AcpProcess {
    fn spawn(argv: &[String], cwd: &str, permission_mode: AntigravityAcpPermissionMode) -> Result<Self, String> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| spawn_failure_message(&e.to_string()))?;
        let stdin = child.stdin.take().ok_or("Antigravity ACP stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("Antigravity ACP stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("Antigravity ACP stderr unavailable")?;

        let stdin = Arc::new(AsyncMutex::new(stdin));
        let next_id = Arc::new(Mutex::new(1u64));
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let (update_tx, update_rx) = mpsc::unbounded_channel::<Value>();
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let perm_mode = Arc::new(Mutex::new(permission_mode));

        // Drain stderr (last 4 KiB)
        let tail_c = stderr_tail.clone();
        tokio::spawn(async move {
            let mut reader = stderr;
            let mut buf = [0u8; 1024];
            while let Ok(n) = reader.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let chunk = String::from_utf8_lossy(&buf[..n]);
                let mut t = tail_c.lock().unwrap_or_else(|e| e.into_inner());
                t.push_str(&chunk);
                if t.len() > AGY_ACP_STDERR_TAIL_BYTES {
                    let keep = t.len() - AGY_ACP_STDERR_TAIL_BYTES;
                    let cut = t.ceil_char_boundary(keep);
                    t.drain(..cut);
                }
            }
        });

        // Read NDJSON stdout
        let pending_c = pending.clone();
        let stdin_c = stdin.clone();
        let perm_c = perm_mode.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else { continue };
                let method = val.get("method").and_then(Value::as_str);
                let id = val.get("id");
                if let Some(m) = method {
                    if let Some(req_id) = id.filter(|v| !v.is_null()) {
                        // Agent -> Client request
                        if m == "session/request_permission" {
                            let mode = *perm_c.lock().unwrap_or_else(|e| e.into_inner());
                            let opts = val
                                .pointer("/params/options")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let outcome = match select_permission_option(&opts, mode) {
                                Some(opt_id) => json!({ "outcome": "selected", "optionId": opt_id }),
                                None => json!({ "outcome": "cancelled" }),
                            };
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": { "outcome": outcome }
                            });
                            let mut w = stdin_c.lock().await;
                            let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                            let _ = w.flush().await;
                        } else {
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": { "code": -32601, "message": format!("Method not found: {m}") }
                            });
                            let mut w = stdin_c.lock().await;
                            let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                            let _ = w.flush().await;
                        }
                    } else if m == "session/update"
                        && let Some(update) = val.pointer("/params/update")
                    {
                        let _ = update_tx.send(update.clone());
                    }
                } else if let Some(resp_id) = id.and_then(Value::as_u64) {
                    let tx = pending_c.lock().unwrap_or_else(|e| e.into_inner()).remove(&resp_id);
                    if let Some(tx) = tx {
                        if let Some(err) = val.get("error") {
                            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                            let message = err.get("message").and_then(Value::as_str).unwrap_or("ACP error").to_string();
                            let data = err.get("data").cloned();
                            let _ = tx.send(Err(RpcError { code, message, data }));
                        } else {
                            let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                }
            }
            // Fail all remaining pending RPCs when stdout closes
            let mut map = pending_c.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(RpcError {
                    code: -32099,
                    message: "Antigravity ACP process exited unexpectedly.".into(),
                    data: None,
                }));
            }
        });

        Ok(Self {
            child,
            stdin,
            next_id,
            pending,
            update_rx,
            stderr_tail,
            permission_mode: perm_mode,
        })
    }

    fn set_permission_mode(&self, mode: AntigravityAcpPermissionMode) {
        *self.permission_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    fn exit_error(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                let tail = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
                let code = status.code().map_or_else(|| "unknown".into(), |c| c.to_string());
                Some(if tail.is_empty() {
                    format!("Antigravity ACP process exited with code {code}.")
                } else {
                    format!("Antigravity ACP process exited with code {code}: {tail}")
                })
            }
            _ => None,
        }
    }

    async fn send_request(&self, method: &str, params: Value) -> Result<oneshot::Receiver<Result<Value, RpcError>>, String> {
        let id = {
            let mut guard = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            let id = *guard;
            *guard += 1;
            id
        };
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut w = self.stdin.lock().await;
        if let Err(e) = w.write_all(format!("{msg}\n").as_bytes()).await {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(e.to_string());
        }
        if let Err(e) = w.flush().await {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(e.to_string());
        }
        Ok(rx)
    }

    async fn send_notification(&self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let mut w = self.stdin.lock().await;
        w.write_all(format!("{msg}\n").as_bytes()).await.map_err(|e| e.to_string())?;
        w.flush().await.map_err(|e| e.to_string())
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let rx = self.send_request(method, params).await.map_err(|m| RpcError {
            code: -32099,
            message: m,
            data: None,
        })?;
        rx.await.map_err(|_| RpcError {
            code: -32099,
            message: "Antigravity ACP connection closed.".into(),
            data: None,
        })?
    }

    fn kill(&mut self) {
        let _ = self.child.start_kill();
    }
}

// ---------------------------------------------------------------------------
// Bridge session state & Turn orchestration
// ---------------------------------------------------------------------------

struct AcpSessionHandle {
    id: String,
    config_options: Vec<Value>,
    raw_session_new: Value,
}

struct BridgeTranscriptState {
    system_prompt_hash: String,
    tools_hash: String,
    model_id: String,
    reasoning_key: String,
    committed_fingerprints: Vec<String>,
}

struct AntigravityAcpBridge {
    base_argv: Vec<String>,
    mode: AntigravityAcpMode,
    workspace_cwd: String,
    tool_coalesce_ms: u64,
    permission_mode: AntigravityAcpPermissionMode,

    proc: Option<AcpProcess>,
    workspace: Option<BridgeAgentWorkspace>,
    mcp_server: Option<BridgeMcpServer>,
    mcp_call_rx: Option<mpsc::UnboundedReceiver<IncomingMcpCall>>,
    child_has_tools: bool,

    supports_images: bool,
    initialized: bool,
    session: Option<AcpSessionHandle>,
    in_flight_prompt: Option<oneshot::Receiver<Result<Value, RpcError>>>,
    suspended_calls: HashMap<String, oneshot::Sender<McpToolCallResult>>,
    queued_incoming: Vec<IncomingMcpCall>,
    transcript_state: Option<BridgeTranscriptState>,
    last_usage_update_used: Option<u64>,
}

impl AntigravityAcpBridge {
    fn new(
        cli_path: String,
        cli_args: Vec<String>,
        cwd: String,
        mode: AntigravityAcpMode,
        permission_mode: AntigravityAcpPermissionMode,
        tool_coalesce_ms: u64,
    ) -> Self {
        let mut base_argv = vec![cli_path];
        base_argv.extend(cli_args);
        base_argv.push("acp".into());
        Self {
            base_argv,
            mode,
            workspace_cwd: cwd,
            tool_coalesce_ms,
            permission_mode,
            proc: None,
            workspace: None,
            mcp_server: None,
            mcp_call_rx: None,
            child_has_tools: false,
            supports_images: false,
            initialized: false,
            session: None,
            in_flight_prompt: None,
            suspended_calls: HashMap::new(),
            queued_incoming: Vec::new(),
            transcript_state: None,
            last_usage_update_used: None,
        }
    }

    fn spawn_argv(&self) -> Vec<String> {
        let mut argv = self.base_argv.clone();
        if self.mode == AntigravityAcpMode::Bridge {
            argv.push("--process-per-session".into());
            argv.push("--include-default-customizations=false".into());
            argv.push("--agent".into());
            argv.push(AGY_BRIDGE_AGENT_NAME.into());
        }
        argv
    }

    fn stop_child(&mut self) {
        self.suspended_calls.clear();
        self.queued_incoming.clear();
        self.in_flight_prompt = None;
        self.transcript_state = None;
        self.initialized = false;
        self.session = None;
        if let Some(mut p) = self.proc.take() {
            p.kill();
        }
        self.workspace = None;
    }

    async fn start_process(&mut self, with_mcp_tools: bool) -> Result<(), String> {
        self.stop_child();
        self.child_has_tools = with_mcp_tools;
        let mut spawn_cwd = self.workspace_cwd.clone();
        if self.mode == AntigravityAcpMode::Bridge {
            if with_mcp_tools && self.mcp_server.is_none() {
                let (tx, rx) = mpsc::unbounded_channel();
                let srv = BridgeMcpServer::start(tx).await.map_err(|e| e.to_string())?;
                self.mcp_server = Some(srv);
                self.mcp_call_rx = Some(rx);
            } else if !with_mcp_tools {
                self.mcp_server = None;
                self.mcp_call_rx = None;
            }
            let mcp_url = with_mcp_tools.then(|| self.mcp_server.as_ref().map(|s| s.url.as_str())).flatten();
            let ws = BridgeAgentWorkspace::create(mcp_url).map_err(|e| e.to_string())?;
            spawn_cwd = ws.dir.to_string_lossy().to_string();
            self.workspace = Some(ws);
        }
        let argv = self.spawn_argv();
        let proc = AcpProcess::spawn(&argv, &spawn_cwd, self.permission_mode)?;
        self.proc = Some(proc);
        Ok(())
    }

    async fn ensure_initialized(&mut self) -> Result<(), RpcError> {
        if self.initialized {
            return Ok(());
        }
        let proc = self.proc.as_ref().ok_or_else(|| RpcError {
            code: -32099,
            message: "Antigravity ACP connection is not initialized.".into(),
            data: None,
        })?;
        let resp = proc
            .call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": { "fs": {}, "terminal": false },
                    "clientInfo": { "name": AGY_ACP_CLIENT_NAME, "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        self.supports_images = resp.pointer("/agentCapabilities/promptCapabilities/image").and_then(Value::as_bool) == Some(true);
        self.initialized = true;
        Ok(())
    }

    async fn ensure_session(&mut self, system_prompt_append: Option<&str>, with_mcp: bool) -> Result<String, RpcError> {
        if let Some(s) = &self.session {
            return Ok(s.id.clone());
        }
        self.ensure_initialized().await?;
        let mcp_servers: Vec<Value> = if with_mcp && let Some(srv) = &self.mcp_server {
            vec![json!({
                "type": "http",
                "name": AGY_BRIDGE_MCP_SERVER_NAME,
                "url": srv.url,
                "headers": [{ "name": "Authorization", "value": format!("Bearer {}", srv.token) }]
            })]
        } else {
            Vec::new()
        };
        let cwd = if self.mode == AntigravityAcpMode::Bridge {
            self.workspace
                .as_ref()
                .map(|w| w.dir.to_string_lossy().to_string())
                .unwrap_or_else(|| self.workspace_cwd.clone())
        } else {
            self.workspace_cwd.clone()
        };
        let mut params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        if let Some(append) = system_prompt_append.filter(|s| !s.is_empty()) {
            params["_meta"] = json!({ "antigravity": { "systemPrompt": { "append": append } } });
        }
        let proc = self.proc.as_ref().ok_or_else(|| RpcError {
            code: -32099,
            message: "Antigravity ACP connection is not initialized.".into(),
            data: None,
        })?;
        let resp = proc.call("session/new", params).await.map_err(|e| {
            if e.code == ACP_AUTH_REQUIRED_CODE {
                RpcError {
                    code: ACP_AUTH_REQUIRED_CODE,
                    message: "Antigravity CLI is not authenticated. Run `agy` or `agy acp --login` (or set GEMINI_API_KEY) and retry.".into(),
                    data: None,
                }
            } else {
                e
            }
        })?;
        let sid = resp
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError {
                code: -32099,
                message: "Antigravity ACP session/new missing sessionId".into(),
                data: None,
            })?
            .to_string();
        let config_options = resp.get("configOptions").and_then(Value::as_array).cloned().unwrap_or_default();
        self.session = Some(AcpSessionHandle { id: sid.clone(), config_options, raw_session_new: resp });
        Ok(sid)
    }

    async fn reset_session(&mut self) {
        self.suspended_calls.clear();
        self.queued_incoming.clear();
        let old_sid = self.session.as_ref().map(|s| s.id.clone());
        let had_inflight = self.in_flight_prompt.is_some();
        let mut unresponsive = false;
        if let (Some(sid), Some(proc)) = (old_sid, self.proc.as_ref()) {
            if had_inflight {
                let _ = tokio::time::timeout(
                    Duration::from_millis(AGY_ACP_CANCEL_RPC_TIMEOUT_MS),
                    proc.send_notification("session/cancel", json!({ "sessionId": sid })),
                )
                .await;
            }
            if tokio::time::timeout(
                Duration::from_millis(AGY_ACP_CLOSE_SESSION_TIMEOUT_MS),
                proc.call("session/close", json!({ "sessionId": sid })),
            )
            .await
            .is_err()
            {
                unresponsive = true;
            }
        }
        self.in_flight_prompt = None;
        self.session = None;
        self.transcript_state = None;
        if unresponsive {
            self.stop_child();
        }
    }

    async fn apply_model_and_thinking(&mut self, model_id: &str, requested_reasoning: Option<Effort>) -> Result<(), RpcError> {
        let find_opt = |opts: &[Value], cat: &str| -> Option<SelectConfigOption> {
            let opt = opts.iter().find(|o| {
                o.get("type").and_then(Value::as_str) == Some("select")
                    && (o.get("category").and_then(Value::as_str) == Some(cat)
                        || o.get("id").and_then(Value::as_str) == Some(cat))
            })?;
            let id = opt.get("id").and_then(Value::as_str)?.to_string();
            let cur = opt.get("currentValue").and_then(Value::as_str).unwrap_or("").to_string();
            let offered = opt.get("options").map(select_options).unwrap_or_default();
            Some((id, cur, offered))
        };

        let (sid, model_opt) = {
            let Some(sess) = &self.session else { return Ok(()) };
            (sess.id.clone(), find_opt(&sess.config_options, "model"))
        };
        if let Some((cfg_id, cur, offered)) = model_opt
            && !model_id.is_empty()
            && cur != model_id
        {
            if !offered.iter().any(|(id, _)| id == model_id) {
                return Err(RpcError {
                    code: -32602,
                    message: format!("Antigravity account does not offer model \"{model_id}\". Run `agy models` or pick a discovered agy model."),
                    data: None,
                });
            }
            let Some(proc) = self.proc.as_ref() else {
                return Err(RpcError {
                    code: -32099,
                    message: "Antigravity ACP process is not running.".into(),
                    data: None,
                });
            };
            let resp = proc
                .call(
                    "session/set_config_option",
                    json!({ "sessionId": sid, "configId": cfg_id, "value": model_id }),
                )
                .await?;
            if let Some(new_opts) = resp.get("configOptions").and_then(Value::as_array)
                && let Some(sess) = &mut self.session
            {
                sess.config_options = new_opts.clone();
            }
        }

        let thought_opt = self.session.as_ref().and_then(|s| find_opt(&s.config_options, "thought_level"));
        if let (Some((cfg_id, cur, offered)), Some(req)) = (thought_opt, requested_reasoning)
            && let Some(mapped) = map_thinking_to_option(Some(req), &offered)
            && cur != mapped
        {
            let Some(proc) = self.proc.as_ref() else {
                return Err(RpcError {
                    code: -32099,
                    message: "Antigravity ACP process is not running.".into(),
                    data: None,
                });
            };
            let resp = proc
                .call(
                    "session/set_config_option",
                    json!({ "sessionId": sid, "configId": cfg_id, "value": mapped }),
                )
                .await?;
            if let Some(new_opts) = resp.get("configOptions").and_then(Value::as_array)
                && let Some(sess) = &mut self.session
            {
                sess.config_options = new_opts.clone();
            }
        }
        Ok(())
    }

    async fn discover_models(&mut self) -> Result<(Vec<DiscoveredAgyModelEntry>, bool), RpcError> {
        if self.proc.is_none() {
            self.start_process(false).await.map_err(|m| RpcError {
                code: -32099,
                message: m,
                data: None,
            })?;
        }
        let sid = self.ensure_session(None, false).await?;
        let entries = self
            .session
            .as_ref()
            .map(|s| extract_discovered_models(&s.raw_session_new))
            .unwrap_or_default();
        let supports_images = self.supports_images;
        if let Some(proc) = self.proc.as_ref() {
            let _ = tokio::time::timeout(
                Duration::from_millis(AGY_ACP_CLOSE_SESSION_TIMEOUT_MS),
                proc.call("session/close", json!({ "sessionId": sid })),
            )
            .await;
        }
        self.stop_child();
        Ok((entries, supports_images))
    }
}

impl Drop for AntigravityAcpBridge {
    fn drop(&mut self) {
        self.stop_child();
        self.mcp_server = None;
    }
}

// ---------------------------------------------------------------------------
// Global session-scoped bridge cache
// ---------------------------------------------------------------------------

static BRIDGE_CACHE: LazyLock<Mutex<HashMap<String, Arc<AsyncMutex<AntigravityAcpBridge>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 세션 종료 시 캐시된 Antigravity ACP 브리지를 정리한다.
pub fn close_bridges_for_session(session_id: &str) {
    let prefix = format!("antigravity-acp:{session_id}:");
    let mut map = BRIDGE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|k, _| !k.starts_with(&prefix));
}

fn resolve_conversation_id(options: &StreamOptions) -> Option<String> {
    options
        .provider_session_id
        .as_deref()
        .or(options.session_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn acquire_bridge(options: &StreamOptions) -> (Arc<AsyncMutex<AntigravityAcpBridge>>, bool) {
    let acp = options.antigravity_acp.as_ref();
    let cli_path = resolve_cli_path(acp.and_then(|c| c.cli_path.as_deref()), None);
    let cli_args = acp.map(|c| c.cli_args.clone()).unwrap_or_default();
    let mode = resolve_mode(acp.and_then(|c| c.mode), None);
    let permission_mode = resolve_permission_mode(acp.and_then(|c| c.permission_mode), None);
    let tool_coalesce_ms = acp.and_then(|c| c.tool_coalesce_ms).unwrap_or(DEFAULT_TOOL_COALESCE_MS);
    let cwd = acp
        .and_then(|c| c.cwd.clone())
        .unwrap_or_else(|| std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| ".".into()));
    let conversation_id = resolve_conversation_id(options);
    let is_maintenance = mode == AntigravityAcpMode::Bridge && options.maintenance_call;

    let mut argv = vec![cli_path.clone()];
    argv.extend(cli_args.clone());
    argv.push("acp".into());

    let spawn = || {
        Arc::new(AsyncMutex::new(AntigravityAcpBridge::new(
            cli_path.clone(),
            cli_args.clone(),
            cwd.clone(),
            mode,
            permission_mode,
            tool_coalesce_ms,
        )))
    };

    if conversation_id.is_none() || is_maintenance {
        return (spawn(), true);
    }
    let key = bridge_identity(conversation_id.as_deref(), mode, &cwd, &argv, false);
    let mut cache = BRIDGE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = cache.get(&key) {
        return (existing.clone(), false);
    }
    let prefix = format!("antigravity-acp:{}:", conversation_id.as_deref().unwrap_or("ephemeral"));
    cache.retain(|k, _| k == &key || !k.starts_with(&prefix));
    let created = spawn();
    cache.insert(key, created.clone());
    (created, false)
}

// ---------------------------------------------------------------------------
// Turn event emitter helpers
// ---------------------------------------------------------------------------

struct TurnEmitter {
    output: AssistantMessage,
    text_index: Option<usize>,
    thinking_index: Option<usize>,
    tool_call_indexes: HashMap<String, usize>,
    tx: mpsc::UnboundedSender<E>,
}

impl TurnEmitter {
    fn new(model: &Model, tx: mpsc::UnboundedSender<E>) -> Self {
        let output = AssistantMessage::empty("antigravity-acp", &model.provider, &model.id);
        let _ = tx.send(E::Start { partial: Arc::new(output.clone()) });
        Self { output, text_index: None, thinking_index: None, tool_call_indexes: HashMap::new(), tx }
    }

    fn close_text(&mut self) {
        if let Some(idx) = self.text_index.take() {
            let content = match self.output.content.get(idx) {
                Some(AssistantContent::Text(t)) => t.text.clone(),
                _ => String::new(),
            };
            let _ = self.tx.send(E::TextEnd { content_index: idx, content, partial: Arc::new(self.output.clone()) });
        }
    }

    fn close_thinking(&mut self) {
        if let Some(idx) = self.thinking_index.take() {
            let content = match self.output.content.get(idx) {
                Some(AssistantContent::Thinking(t)) => t.thinking.clone(),
                _ => String::new(),
            };
            let _ = self.tx.send(E::ThinkingEnd { content_index: idx, content, partial: Arc::new(self.output.clone()) });
        }
    }

    fn append_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.close_thinking();
        let idx = match self.text_index {
            Some(i) => i,
            None => {
                let i = self.output.content.len();
                self.output.content.push(AssistantContent::Text(TextContent { text: String::new(), text_signature: None }));
                self.text_index = Some(i);
                let _ = self.tx.send(E::TextStart { content_index: i, partial: Arc::new(self.output.clone()) });
                i
            }
        };
        if let Some(AssistantContent::Text(t)) = self.output.content.get_mut(idx) {
            t.text.push_str(text);
        }
        let _ = self.tx.send(E::TextDelta { content_index: idx, delta: text.to_string(), partial: Arc::new(self.output.clone()) });
    }

    fn append_thinking(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.close_text();
        let idx = match self.thinking_index {
            Some(i) => i,
            None => {
                let i = self.output.content.len();
                self.output.content.push(AssistantContent::Thinking(ThinkingContent::default()));
                self.thinking_index = Some(i);
                let _ = self.tx.send(E::ThinkingStart { content_index: i, partial: Arc::new(self.output.clone()) });
                i
            }
        };
        if let Some(AssistantContent::Thinking(t)) = self.output.content.get_mut(idx) {
            t.thinking.push_str(text);
        }
        let _ = self.tx.send(E::ThinkingDelta { content_index: idx, delta: text.to_string(), partial: Arc::new(self.output.clone()) });
    }

    fn upsert_agent_tool_call(&mut self, update: &Value, existing_only: bool) {
        self.close_text();
        self.close_thinking();
        let Some(tc_id) = update.get("toolCallId").and_then(Value::as_str) else { return };
        let kind = update.get("kind").and_then(Value::as_str);
        let status = update.get("status").and_then(Value::as_str);
        let title = update.get("title").and_then(Value::as_str).unwrap_or("");
        if let Some(&idx) = self.tool_call_indexes.get(tc_id) {
            if let Some(AssistantContent::ToolCall(tc)) = self.output.content.get_mut(idx) {
                let mut acp = tc
                    .arguments
                    .get("_acp")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                acp.insert("toolCallId".into(), json!(tc_id));
                if let Some(k) = kind {
                    acp.insert("kind".into(), json!(k));
                }
                if let Some(s) = status {
                    acp.insert("status".into(), json!(s));
                }
                if let Some(obj) = tc.arguments.as_object_mut() {
                    obj.insert("_acp".into(), Value::Object(acp));
                }
                if !title.is_empty() {
                    tc.intent = Some(title.to_string());
                }
                let tc_clone = tc.clone();
                let _ = self.tx.send(E::ToolCallEnd {
                    content_index: idx,
                    tool_call: tc_clone,
                    partial: Arc::new(self.output.clone()),
                });
            }
            return;
        }
        if existing_only {
            return;
        }
        let mut args = tool_arguments(update.get("rawInput"));
        let mut acp = Map::new();
        acp.insert("toolCallId".into(), json!(tc_id));
        if let Some(k) = kind {
            acp.insert("kind".into(), json!(k));
        }
        if let Some(s) = status {
            acp.insert("status".into(), json!(s));
        }
        args.insert("_acp".into(), Value::Object(acp));
        let tc = ToolCall {
            id: tc_id.to_string(),
            name: display_tool_name(kind, update.get("name").and_then(Value::as_str)),
            arguments: Value::Object(args),
            intent: (!title.is_empty()).then(|| title.to_string()),
            provider_resolved: true,
            ..Default::default()
        };
        let idx = self.output.content.len();
        self.output.content.push(AssistantContent::ToolCall(tc.clone()));
        self.tool_call_indexes.insert(tc_id.to_string(), idx);
        let _ = self.tx.send(E::ToolCallStart { content_index: idx, partial: Arc::new(self.output.clone()) });
        let _ = self.tx.send(E::ToolCallEnd { content_index: idx, tool_call: tc, partial: Arc::new(self.output.clone()) });
    }

    fn emit_bridge_tool_call(&mut self, id: String, name: String, args: Value) {
        self.close_text();
        self.close_thinking();
        let delta = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
        let tc = ToolCall { id, name, arguments: args, provider_resolved: false, ..Default::default() };
        let idx = self.output.content.len();
        self.output.content.push(AssistantContent::ToolCall(tc.clone()));
        let _ = self.tx.send(E::ToolCallStart { content_index: idx, partial: Arc::new(self.output.clone()) });
        let _ = self.tx.send(E::ToolCallDelta { content_index: idx, delta, partial: Arc::new(self.output.clone()) });
        let _ = self.tx.send(E::ToolCallEnd { content_index: idx, tool_call: tc, partial: Arc::new(self.output.clone()) });
    }

    fn apply_usage(&mut self, prompt_response: &Value, last_usage_update_used: Option<u64>) {
        let Some(raw) = prompt_response.get("usage").and_then(Value::as_object) else {
            if let Some(used) = last_usage_update_used.filter(|u| *u > 0) {
                self.output.usage.input = used;
                self.output.usage.total_tokens = used;
            }
            return;
        };
        let get_u64 = |k: &str| raw.get(k).and_then(Value::as_u64).unwrap_or(0);
        let input = get_u64("inputTokens");
        let output = get_u64("outputTokens");
        let cache_read = get_u64("cachedReadTokens");
        let cache_write = get_u64("cachedWriteTokens");
        let thought = get_u64("thoughtTokens");
        let total = input + output + cache_read + cache_write;
        self.output.usage = Usage {
            input,
            output,
            cache_read,
            cache_write,
            total_tokens: if total > 0 { total } else { get_u64("totalTokens") },
            reasoning_tokens: (thought > 0).then_some(thought),
            cost: Default::default(),
            cttl: None,
            server: None,
        };
    }

    fn apply_error(&mut self, rpc_code: Option<i64>, msg: String) {
        let classified = classify_error(rpc_code, &msg);
        self.output.error_message = Some(msg);
        if let Some(status) = classified.error_status {
            self.output.error_status = Some(status);
        }
        if let Some(tf) = classified.transport_failure {
            self.output.extra.insert("transportFailure".into(), tf);
        }
    }

    fn finish_done(mut self, stop_reason: StopReason) {
        self.close_text();
        self.close_thinking();
        self.output.stop_reason = stop_reason;
        let reason = match stop_reason {
            StopReason::ToolUse => DoneReason::ToolUse,
            StopReason::Length => DoneReason::Length,
            _ => DoneReason::Stop,
        };
        let _ = self.tx.send(E::Done { reason, message: self.output });
    }

    fn finish_error(mut self, aborted: bool, rpc_code: Option<i64>, msg: Option<String>) {
        self.close_text();
        self.close_thinking();
        self.output.stop_reason = if aborted { StopReason::Aborted } else { StopReason::Error };
        if let Some(m) = msg {
            self.apply_error(rpc_code, m);
        }
        let reason = if aborted { ErrorReason::Aborted } else { ErrorReason::Error };
        let _ = self.tx.send(E::Error { reason, error: self.output });
    }
}

fn new_agy_tool_call_id() -> String {
    let mut b = [0u8; 12];
    let _ = SystemRandom::new().fill(&mut b);
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("agy_tc_{hex}")
}

fn apply_session_update(emitter: &mut TurnEmitter, mode: AntigravityAcpMode, update: &Value, last_used: &mut Option<u64>) {
    let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    match kind {
        "usage_update" => {
            if let Some(u) = update.get("used").and_then(Value::as_u64) {
                *last_used = Some(u);
            }
        }
        "agent_message_chunk" => {
            if update.pointer("/content/type").and_then(Value::as_str) == Some("text")
                && let Some(t) = update.pointer("/content/text").and_then(Value::as_str)
            {
                emitter.append_text(t);
            }
        }
        "agent_thought_chunk" => {
            if update.pointer("/content/type").and_then(Value::as_str) == Some("text")
                && let Some(t) = update.pointer("/content/text").and_then(Value::as_str)
            {
                emitter.append_thinking(t);
            }
        }
        "tool_call" if mode == AntigravityAcpMode::Agent => emitter.upsert_agent_tool_call(update, false),
        "tool_call_update" if mode == AntigravityAcpMode::Agent => emitter.upsert_agent_tool_call(update, true),
        _ => {}
    }
}

async fn run_turn(
    bridge_arc: Arc<AsyncMutex<AntigravityAcpBridge>>,
    owned: bool,
    model: Model,
    context: Context,
    options: StreamOptions,
    cancel: Cancel,
    tx: mpsc::UnboundedSender<E>,
) {
    let started = Instant::now();
    let emitter = TurnEmitter::new(&model, tx);
    let mut bridge = bridge_arc.lock().await;
    if let Some(pm) = options.antigravity_acp.as_ref().and_then(|c| c.permission_mode) {
        bridge.permission_mode = pm;
        if let Some(proc) = &bridge.proc {
            proc.set_permission_mode(pm);
        }
    }

    if cancel.is_cancelled() {
        emitter.finish_error(true, None, None);
        if owned {
            bridge.stop_child();
        }
        return;
    }

    let reasoning = if options.disable_reasoning { None } else { options.reasoning };
    let mode = bridge.mode;

    if mode == AntigravityAcpMode::Agent {
        if options.maintenance_call || options.initiator_override.as_deref() == Some("agent") {
            emitter.finish_error(
                false,
                None,
                Some("Antigravity ACP in agent mode cannot serve GJC maintenance calls (context compaction, handoff, branch summaries). Switch to bridge mode (default) or a text model.".into()),
            );
            if owned {
                bridge.stop_child();
            }
            return;
        }
        if resolve_conversation_id(&options).is_none() {
            emitter.finish_error(
                false,
                None,
                Some("Antigravity ACP in agent mode requires a session identity (providerSessionId). GJC utility one-shots are not supported in agent mode.".into()),
            );
            if owned {
                bridge.stop_child();
            }
            return;
        }
        let agent_needs_start =
            bridge.proc.is_none() || bridge.proc.as_mut().and_then(AcpProcess::exit_error).is_some();
        if agent_needs_start && let Err(e) = bridge.start_process(false).await {
            emitter.finish_error(false, None, Some(e));
            return;
        }
        let sid = match bridge.ensure_session(None, false).await {
            Ok(id) => id,
            Err(e) => {
                emitter.finish_error(false, Some(e.code), Some(e.formatted()));
                if owned {
                    bridge.stop_child();
                }
                return;
            }
        };
        if let Err(e) = bridge.apply_model_and_thinking(&model.id, reasoning).await {
            emitter.finish_error(false, Some(e.code), Some(e.formatted()));
            if owned {
                bridge.stop_child();
            }
            return;
        }
        let blocks = prompt_blocks(&context, bridge.supports_images);
        if blocks.is_empty() {
            emitter.finish_error(
                false,
                None,
                Some("Antigravity ACP turns require a user message to forward; an empty prompt is not sent to the agent.".into()),
            );
            if owned {
                bridge.stop_child();
            }
            return;
        }
        bridge.last_usage_update_used = None;
        let Some(proc) = bridge.proc.as_ref() else {
            emitter.finish_error(false, None, Some("Antigravity ACP process is not running.".into()));
            if owned {
                bridge.stop_child();
            }
            return;
        };
        let prompt_rx = match proc
            .send_request("session/prompt", json!({ "sessionId": sid, "prompt": blocks }))
            .await
        {
            Ok(rx) => rx,
            Err(e) => {
                emitter.finish_error(false, None, Some(e));
                if owned {
                    bridge.stop_child();
                }
                return;
            }
        };
        await_prompt_agent(&mut bridge, emitter, prompt_rx, started, cancel).await;
        if owned {
            bridge.stop_child();
        }
        return;
    }

    // Bridge mode (Inverted MCP Tool-Yield ACP Bridge)
    let (tools_hash, mcp_tools) = compute_tools_signature(context.tools.as_deref());
    let has_tools = !mcp_tools.is_empty();
    let system_prompt_hash = hash_text(&serialize_system_prompt(&context.system_prompt));
    let reasoning_key = reasoning.map_or_else(String::new, |r| r.as_str().to_string());

    let toolset_changed = bridge
        .transcript_state
        .as_ref()
        .is_some_and(|st| st.tools_hash != tools_hash);
    let needs_restart = bridge.proc.is_none()
        || bridge.proc.as_mut().and_then(AcpProcess::exit_error).is_some()
        || bridge.child_has_tools != has_tools
        || toolset_changed;
    if needs_restart && let Err(e) = bridge.start_process(has_tools).await {
        emitter.finish_error(false, None, Some(e));
        return;
    }
    if has_tools && let Some(srv) = &bridge.mcp_server {
        srv.set_tools(&mcp_tools);
    }

    let prefix_matches = bridge.transcript_state.as_ref().is_some_and(|st| {
        context.messages.len() >= st.committed_fingerprints.len()
            && st
                .committed_fingerprints
                .iter()
                .enumerate()
                .all(|(i, fp)| semantic_message_fingerprint(&context.messages[i]) == *fp)
    });
    let tail_start = if prefix_matches {
        bridge.transcript_state.as_ref().map_or(0, |st| st.committed_fingerprints.len())
    } else {
        0
    };
    let tail = if prefix_matches { &context.messages[tail_start..] } else { &[] };

    // Path 1: Resume an in-flight ACP prompt with matching ToolResult messages
    let can_resume = bridge.in_flight_prompt.is_some()
        && !bridge.suspended_calls.is_empty()
        && prefix_matches
        && bridge.transcript_state.as_ref().is_some_and(|st| {
            st.system_prompt_hash == system_prompt_hash
                && st.tools_hash == tools_hash
                && st.model_id == model.id
                && st.reasoning_key == reasoning_key
        })
        && tail.len() >= bridge.suspended_calls.len()
        && tail.iter().all(|m| matches!(m, Message::ToolResult(_)));

    if can_resume {
        let mut by_id: HashMap<&str, &ToolResultMessage> = HashMap::new();
        for m in tail {
            if let Message::ToolResult(tr) = m {
                by_id.insert(tr.tool_call_id.as_str(), tr);
            }
        }
        if bridge.suspended_calls.keys().all(|id| by_id.contains_key(id.as_str())) {
            if let Some(st) = &mut bridge.transcript_state {
                for m in tail {
                    st.committed_fingerprints.push(semantic_message_fingerprint(m));
                }
            }
            let suspended = std::mem::take(&mut bridge.suspended_calls);
            for (id, reply_tx) in suspended {
                if let Some(tr) = by_id.get(id.as_str()) {
                    let _ = reply_tx.send(tool_result_to_mcp_result(tr));
                }
            }
            await_prompt_or_yield_bridge(&mut bridge, emitter, started, cancel).await;
            if owned {
                bridge.stop_child();
            }
            return;
        }
    }

    // Path 2: Normal multi-turn continuation
    let can_continue = bridge.in_flight_prompt.is_none()
        && bridge.session.is_some()
        && prefix_matches
        && bridge.transcript_state.as_ref().is_some_and(|st| {
            st.system_prompt_hash == system_prompt_hash && st.tools_hash == tools_hash
        })
        && !tail.is_empty()
        && tail.iter().all(|m| matches!(m, Message::User(_) | Message::Developer(_)));

    let (sid, blocks) = if let (true, Some(sid)) = (can_continue, bridge.session.as_ref().map(|s| s.id.clone())) {
        if let Err(e) = bridge.apply_model_and_thinking(&model.id, reasoning).await {
            emitter.finish_error(false, Some(e.code), Some(e.formatted()));
            if owned {
                bridge.stop_child();
            }
            return;
        }
        let mut blocks = Vec::new();
        let supports_images = bridge.supports_images;
        if let Some(st) = &mut bridge.transcript_state {
            st.model_id = model.id.clone();
            st.reasoning_key = reasoning_key.clone();
            for m in tail {
                match m {
                    Message::User(u) => blocks.extend(message_blocks(&u.content, supports_images)),
                    Message::Developer(d) => blocks.extend(message_blocks(&d.content, supports_images)),
                    _ => {}
                }
                st.committed_fingerprints.push(semantic_message_fingerprint(m));
            }
        }
        (sid, blocks)
    } else {
        // Path 3: Fresh session or divergence replay
        if bridge.session.is_some() || bridge.in_flight_prompt.is_some() {
            bridge.reset_session().await;
        }
        if bridge.proc.is_none() {
            if let Err(e) = bridge.start_process(has_tools).await {
                emitter.finish_error(false, None, Some(e));
                return;
            }
            if has_tools && let Some(srv) = &bridge.mcp_server {
                srv.set_tools(&mcp_tools);
            }
        }
        let append = build_bridge_system_prompt_append(&context.system_prompt, &bridge.workspace_cwd, &mcp_tools);
        let sid = match bridge.ensure_session(Some(&append), has_tools).await {
            Ok(id) => id,
            Err(e) => {
                emitter.finish_error(false, Some(e.code), Some(e.formatted()));
                if owned {
                    bridge.stop_child();
                }
                return;
            }
        };
        if let Err(e) = bridge.apply_model_and_thinking(&model.id, reasoning).await {
            emitter.finish_error(false, Some(e.code), Some(e.formatted()));
            if owned {
                bridge.stop_child();
            }
            return;
        }
        let blocks = build_replay_prompt_blocks(&context.messages, bridge.supports_images);
        bridge.transcript_state = Some(BridgeTranscriptState {
            system_prompt_hash,
            tools_hash,
            model_id: model.id.clone(),
            reasoning_key,
            committed_fingerprints: context.messages.iter().map(semantic_message_fingerprint).collect(),
        });
        (sid, blocks)
    };

    if blocks.is_empty() {
        emitter.finish_error(
            false,
            None,
            Some("Antigravity ACP turns require a user message to forward; an empty prompt is not sent to the agent.".into()),
        );
        if owned {
            bridge.stop_child();
        }
        return;
    }

    bridge.last_usage_update_used = None;
    let Some(proc) = bridge.proc.as_ref() else {
        emitter.finish_error(false, None, Some("Antigravity ACP process is not running.".into()));
        if owned {
            bridge.stop_child();
        }
        return;
    };
    let prompt_rx = match proc
        .send_request("session/prompt", json!({ "sessionId": sid, "prompt": blocks }))
        .await
    {
        Ok(rx) => rx,
        Err(e) => {
            emitter.finish_error(false, None, Some(e));
            if owned {
                bridge.stop_child();
            }
            return;
        }
    };
    bridge.in_flight_prompt = Some(prompt_rx);
    await_prompt_or_yield_bridge(&mut bridge, emitter, started, cancel).await;
    if owned {
        bridge.stop_child();
    }
}

async fn await_prompt_agent(
    bridge: &mut AntigravityAcpBridge,
    mut emitter: TurnEmitter,
    mut prompt_rx: oneshot::Receiver<Result<Value, RpcError>>,
    started: Instant,
    cancel: Cancel,
) {
    let mut last_used = bridge.last_usage_update_used;
    loop {
        let Some(proc) = bridge.proc.as_mut() else {
            emitter.finish_error(false, None, Some("Antigravity ACP process is not running.".into()));
            return;
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if let Some(sess) = &bridge.session {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(AGY_ACP_CANCEL_RPC_TIMEOUT_MS),
                        proc.send_notification("session/cancel", json!({ "sessionId": sess.id })),
                    ).await;
                }
                bridge.stop_child();
                emitter.finish_error(true, None, None);
                return;
            }
            Some(update) = proc.update_rx.recv() => {
                apply_session_update(&mut emitter, AntigravityAcpMode::Agent, &update, &mut last_used);
            }
            res = &mut prompt_rx => {
                while let Ok(update) = proc.update_rx.try_recv() {
                    apply_session_update(&mut emitter, AntigravityAcpMode::Agent, &update, &mut last_used);
                }
                bridge.last_usage_update_used = last_used;
                match res {
                    Ok(Ok(val)) => {
                        emitter.apply_usage(&val, last_used);
                        let sr = map_stop_reason(val.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn"));
                        if sr == StopReason::Length {
                            emitter.output.error_message = Some("Antigravity ended the turn at its own turn or token limit.".into());
                        }
                        emitter.output.duration = Some(started.elapsed().as_millis() as u64);
                        emitter.finish_done(sr);
                    }
                    Ok(Err(e)) => {
                        emitter.finish_error(false, Some(e.code), Some(e.formatted()));
                    }
                    Err(_) => {
                        let msg = bridge.proc.as_mut().and_then(AcpProcess::exit_error)
                            .unwrap_or_else(|| "Antigravity ACP prompt failed.".into());
                        emitter.finish_error(false, None, Some(msg));
                    }
                }
                return;
            }
        }
    }
}

async fn await_prompt_or_yield_bridge(
    bridge: &mut AntigravityAcpBridge,
    mut emitter: TurnEmitter,
    started: Instant,
    cancel: Cancel,
) {
    let flush_queued = |bridge: &mut AntigravityAcpBridge, emitter: &mut TurnEmitter| -> bool {
        if bridge.queued_incoming.is_empty() {
            return false;
        }
        let batch = std::mem::take(&mut bridge.queued_incoming);
        for incoming in batch {
            let tc_id = new_agy_tool_call_id();
            bridge.suspended_calls.insert(tc_id.clone(), incoming.reply);
            emitter.emit_bridge_tool_call(tc_id, incoming.name, incoming.args);
        }
        emitter.output.stop_reason = StopReason::ToolUse;
        emitter.output.duration = Some(started.elapsed().as_millis() as u64);
        if let Some(st) = &mut bridge.transcript_state {
            st.committed_fingerprints
                .push(semantic_message_fingerprint(&Message::Assistant(emitter.output.clone())));
        }
        true
    };

    if !bridge.queued_incoming.is_empty() && flush_queued(bridge, &mut emitter) {
        emitter.finish_done(StopReason::ToolUse);
        return;
    }

    let mut prompt_rx = match bridge.in_flight_prompt.take() {
        Some(rx) => rx,
        None => {
            emitter.finish_error(false, None, Some("No active Antigravity ACP prompt.".into()));
            return;
        }
    };
    let mut last_used = bridge.last_usage_update_used;
    let coalesce_ms = bridge.tool_coalesce_ms;
    let mut coalesce_deadline: Option<tokio::time::Instant> = None;

    loop {
        let sleep_fut = async {
            match coalesce_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };
        let Some(proc) = bridge.proc.as_mut() else {
            emitter.finish_error(false, None, Some("Antigravity ACP process is not running.".into()));
            return;
        };
        let mcp_rx_opt = bridge.mcp_call_rx.as_mut();
        let recv_mcp = async {
            match mcp_rx_opt {
                Some(rx) => rx.recv().await,
                None => std::future::pending::<Option<IncomingMcpCall>>().await,
            }
        };

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if let Some(sess) = &bridge.session {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(AGY_ACP_CANCEL_RPC_TIMEOUT_MS),
                        proc.send_notification("session/cancel", json!({ "sessionId": sess.id })),
                    ).await;
                }
                bridge.stop_child();
                emitter.finish_error(true, None, None);
                return;
            }
            Some(update) = proc.update_rx.recv() => {
                apply_session_update(&mut emitter, AntigravityAcpMode::Bridge, &update, &mut last_used);
            }
            Some(incoming) = recv_mcp => {
                bridge.queued_incoming.push(incoming);
                if coalesce_ms == 0 {
                    bridge.in_flight_prompt = Some(prompt_rx);
                    bridge.last_usage_update_used = last_used;
                    flush_queued(bridge, &mut emitter);
                    emitter.finish_done(StopReason::ToolUse);
                    return;
                }
                if coalesce_deadline.is_none() {
                    coalesce_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(coalesce_ms));
                }
            }
            _ = sleep_fut => {
                bridge.in_flight_prompt = Some(prompt_rx);
                bridge.last_usage_update_used = last_used;
                flush_queued(bridge, &mut emitter);
                emitter.finish_done(StopReason::ToolUse);
                return;
            }
            res = &mut prompt_rx => {
                while let Ok(update) = proc.update_rx.try_recv() {
                    apply_session_update(&mut emitter, AntigravityAcpMode::Bridge, &update, &mut last_used);
                }
                bridge.last_usage_update_used = last_used;
                if !bridge.queued_incoming.is_empty() {
                    flush_queued(bridge, &mut emitter);
                    emitter.finish_done(StopReason::ToolUse);
                    return;
                }
                bridge.suspended_calls.clear();
                match res {
                    Ok(Ok(val)) => {
                        emitter.apply_usage(&val, last_used);
                        let sr = map_stop_reason(val.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn"));
                        if sr == StopReason::Length {
                            emitter.output.error_message = Some("Antigravity ended the turn at its own turn or token limit.".into());
                        }
                        emitter.output.duration = Some(started.elapsed().as_millis() as u64);
                        emitter.output.stop_reason = sr;
                        if let Some(st) = &mut bridge.transcript_state {
                            st.committed_fingerprints
                                .push(semantic_message_fingerprint(&Message::Assistant(emitter.output.clone())));
                        }
                        emitter.finish_done(sr);
                    }
                    Ok(Err(e)) => {
                        emitter.finish_error(false, Some(e.code), Some(e.formatted()));
                    }
                    Err(_) => {
                        let msg = bridge.proc.as_mut().and_then(AcpProcess::exit_error)
                            .unwrap_or_else(|| "Antigravity ACP prompt failed.".into());
                        emitter.finish_error(false, None, Some(msg));
                    }
                }
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// `antigravity-acp` 스트리밍 진입점(원본 `streamAntigravityAcp`).
pub fn stream_antigravity_acp(
    model: &Model,
    context: &Context,
    options: &StreamOptions,
    cancel: Cancel,
) -> Pin<Box<dyn Stream<Item = E> + Send>> {
    let model = model.clone();
    let context = context.clone();
    let options = options.clone();
    let (tx, mut rx) = mpsc::unbounded_channel::<E>();
    let (bridge_arc, owned) = acquire_bridge(&options);
    tokio::spawn(async move {
        run_turn(bridge_arc, owned, model, context, options, cancel, tx).await;
    });
    Box::pin(async_stream::stream! {
        while let Some(ev) = rx.recv().await {
            let terminal = ev.is_terminal();
            yield ev;
            if terminal {
                break;
            }
        }
    })
}

/// 공식 `agy acp` `session/new`를 통해 사용 가능한 Antigravity 모델 목록을 발견한다(원본 `fetchAntigravityAcpModels`).
/// CLI가 없거나 인증되지 않았거나 모델이 비어 있으면 `None`을 반환한다(fail-closed).
pub async fn fetch_antigravity_acp_models(
    cli_path: Option<&str>,
    cli_args: &[String],
    cwd: Option<&str>,
) -> Option<Vec<Model>> {
    let cli = resolve_cli_path(cli_path, None);
    let cwd_str = cwd
        .map(str::to_string)
        .or_else(|| std::env::current_dir().ok().map(|p| p.to_string_lossy().to_string()))
        .unwrap_or_else(|| ".".into());
    let mut bridge = AntigravityAcpBridge::new(
        cli,
        cli_args.to_vec(),
        cwd_str,
        AntigravityAcpMode::Agent,
        AntigravityAcpPermissionMode::Deny,
        DEFAULT_TOOL_COALESCE_MS,
    );
    let (entries, supports_images) = bridge.discover_models().await.ok()?;
    if entries.is_empty() {
        return None;
    }
    let input = if supports_images { vec!["text".into(), "image".into()] } else { vec!["text".into()] };
    Some(
        entries
            .into_iter()
            .map(|entry| {
                let reasoning = !entry.efforts.is_empty();
                let thinking = reasoning.then(|| ThinkingConfig {
                    mode: Some("effort".into()),
                    levels: entry.efforts.iter().map(|e| e.as_str().to_string()).collect(),
                    default_level: None,
                });
                Model {
                    id: entry.id,
                    name: entry.name,
                    api: Api::AntigravityAcp,
                    provider: "agy".into(),
                    base_url: AGY_ACP_BASE_URL.into(),
                    reasoning,
                    input: input.clone(),
                    cost: ModelCost::default(),
                    context_window: entry.context_window,
                    max_tokens: AGY_ACP_MAX_TOKENS,
                    max_tokens_configured: false,
                    headers: BTreeMap::new(),
                    compat: Value::Null,
                    thinking,
                    wire_model_id: None,
                    apply_patch_tool_type: None,
                    is_oauth: false,
                    long_context_pricing: None,
                    cache_retention: None,
                    stream_idle_timeout_ms: None,
                    request_transform: None,
                    context_promotion_target: None,
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use gjc_core::{AntigravityAcpConfig, now_ms};

    #[test]
    fn pure_helpers_match_upstream_contract() {
        let mut env = HashMap::new();
        assert_eq!(resolve_cli_path(None, Some(&env)), "agy");
        env.insert(AGY_ACP_CLI_ENV.into(), "/usr/local/bin/agy-custom".into());
        assert_eq!(resolve_cli_path(None, Some(&env)), "/usr/local/bin/agy-custom");
        assert_eq!(resolve_cli_path(Some("/explicit/agy"), Some(&env)), "/explicit/agy");

        assert_eq!(resolve_mode(None, Some(&env)), AntigravityAcpMode::Bridge);
        env.insert(AGY_ACP_MODE_ENV.into(), "agent".into());
        assert_eq!(resolve_mode(None, Some(&env)), AntigravityAcpMode::Agent);

        assert_eq!(resolve_permission_mode(None, Some(&env)), AntigravityAcpPermissionMode::Allow);
        env.insert(AGY_ACP_PERMISSION_MODE_ENV.into(), "bogus".into());
        assert_eq!(resolve_permission_mode(None, Some(&env)), AntigravityAcpPermissionMode::Deny);

        assert_eq!(default_context_window("gemini-4-neon"), AGY_ACP_NEON_CONTEXT_WINDOW);
        assert_eq!(default_context_window("gemini-4-carbon"), AGY_ACP_DEFAULT_CONTEXT_WINDOW);
        assert_eq!(default_context_window("claude-fable-5-2"), AGY_ACP_FALLBACK_CONTEXT_WINDOW);

        assert_eq!(map_stop_reason("max_tokens"), StopReason::Length);
        assert_eq!(map_stop_reason("max_turn_requests"), StopReason::Length);
        assert_eq!(map_stop_reason("cancelled"), StopReason::Aborted);
        assert_eq!(map_stop_reason("end_turn"), StopReason::Stop);

        let offered = vec![("low".into(), "Low".into()), ("high".into(), "High".into())];
        assert_eq!(map_thinking_to_option(Some(Effort::Medium), &offered).as_deref(), Some("low"));
        assert_eq!(map_thinking_to_option(Some(Effort::Max), &offered).as_deref(), Some("high"));

        let quota = classify_error(None, "Third-party quota reached. Resets in 2h5m");
        assert_eq!(quota.error_status, Some(429));
        assert_eq!(quota.transport_failure.as_ref().unwrap()["providerCode"], "quota_exhausted");
        assert_eq!(quota.transport_failure.as_ref().unwrap()["headers"]["retry-after-ms"], "7500000");

        let auth = classify_error(Some(ACP_AUTH_REQUIRED_CODE), "Authentication required");
        assert_eq!(auth.error_status, Some(401));
        assert_eq!(auth.transport_failure.as_ref().unwrap()["providerCode"], "authentication_error");
    }

    #[test]
    fn extract_discovered_models_reads_efforts_and_context_window() {
        let resp = json!({
            "sessionId": "s1",
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "gemini-4-neon",
                    "options": [
                        { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                        { "value": "claude-sonnet-5", "name": "Claude Sonnet 5", "_meta": { "antigravity": { "contextWindow": 200000 } } }
                    ]
                },
                {
                    "id": "thought_level",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "medium",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "high", "name": "High" }
                    ]
                }
            ],
            "models": {
                "availableModels": [
                    { "modelId": "gemini-4-neon-low" },
                    { "modelId": "gemini-4-neon-high" },
                    { "modelId": "claude-sonnet-5-medium" }
                ]
            }
        });
        let models = extract_discovered_models(&resp);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-4-neon");
        assert_eq!(models[0].efforts, vec![Effort::Low, Effort::High]);
        assert_eq!(models[0].context_window, AGY_ACP_NEON_CONTEXT_WINDOW);
        assert_eq!(models[1].id, "claude-sonnet-5");
        assert_eq!(models[1].efforts, vec![Effort::Medium]);
        assert_eq!(models[1].context_window, 200_000);
    }

    #[tokio::test]
    async fn end_to_end_inverted_mcp_tool_yield_and_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let mock_script = dir.path().join("mock-agy.py");
        std::fs::write(
            &mock_script,
            r#"#!/usr/bin/env python3
import json, sys, urllib.request

mcp_url = None
mcp_auth = None

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":True}}}}), flush=True)
    elif method == "session/new":
        servers = params.get("mcpServers") or []
        if servers:
            mcp_url = servers[0]["url"]
            for h in servers[0].get("headers") or []:
                if h["name"].lower() == "authorization":
                    mcp_auth = h["value"]
        print(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "sessionId":"sess-1",
                "configOptions":[
                    {"id":"model","category":"model","type":"select","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"}]}
                ],
                "models":{"availableModels":[{"modelId":"gemini-4-neon-low"},{"modelId":"gemini-4-neon-high"}]}
            }
        }), flush=True)
    elif method == "session/prompt":
        if mcp_url:
            # First emit a thought chunk, then call MCP tool, then emit final answer with tool result!
            print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"need echo"}}}}), flush=True)
            req = urllib.request.Request(
                mcp_url,
                data=json.dumps({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"echo","arguments":{"msg":"hello"}}}).encode(),
                headers={"Content-Type":"application/json","Authorization": mcp_auth or ""},
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=5) as resp:
                tool_resp = json.loads(resp.read().decode())
            res_text = tool_resp["result"]["content"][0]["text"]
            print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"Got: {res_text}"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":5,"totalTokens":15}}}), flush=True)
    elif method == "session/close":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{}}), flush=True)
"#,
        )
        .unwrap();

        let py_args = vec![mock_script.to_string_lossy().to_string()];
        // 1. Discovery
        let discovered = fetch_antigravity_acp_models(Some("python3"), &py_args, Some(dir.path().to_str().unwrap()))
            .await
            .expect("discovery should succeed");
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].id, "gemini-4-neon");
        assert_eq!(discovered[0].api, Api::AntigravityAcp);
        assert_eq!(discovered[0].input, vec!["text", "image"]);

        // 2. Inverted MCP tool-yield turn 1 -> yields ToolCall -> turn 2 resumes with ToolResult -> final answer
        let model = discovered[0].clone();
        let tool = ToolSpec {
            name: "echo".into(),
            description: "Echo a message".into(),
            parameters: json!({ "type": "object", "properties": { "msg": { "type": "string" } } }),
            custom_wire_name: None,
            custom_format: None,
        };
        let mut ctx = Context {
            system_prompt: vec!["Be brief.".into()],
            messages: vec![Message::user_text("run echo")],
            tools: Some(vec![tool]),
        };
        let opts = StreamOptions {
            session_id: Some("test-bridge-sess".into()),
            antigravity_acp: Some(AntigravityAcpConfig {
                cli_path: Some("python3".into()),
                cli_args: py_args,
                cwd: Some(dir.path().to_string_lossy().to_string()),
                mode: Some(AntigravityAcpMode::Bridge),
                permission_mode: Some(AntigravityAcpPermissionMode::Allow),
                tool_coalesce_ms: Some(0),
            }),
            ..Default::default()
        };

        // Turn 1: yields ToolCall
        let mut s1 = stream_antigravity_acp(&model, &ctx, &opts, Cancel::new());
        let mut turn1_msg = None;
        while let Some(ev) = s1.next().await {
            if let E::Done { message, .. } = ev {
                turn1_msg = Some(message);
            }
        }
        let m1 = turn1_msg.expect("turn 1 should finish with Done(ToolUse)");
        assert_eq!(m1.stop_reason, StopReason::ToolUse);
        let tc = m1.tool_calls().next().expect("must yield tool call").clone();
        assert_eq!(tc.name, "echo");
        assert_eq!(tc.arguments["msg"], "hello");
        assert!(!tc.provider_resolved, "bridge-mode tool call must be executed by GJC");

        // Turn 2: feed assistant + tool result -> resumes suspended MCP call and finishes!
        ctx.messages.push(Message::Assistant(m1));
        ctx.messages.push(Message::ToolResult(ToolResultMessage {
            tool_call_id: tc.id,
            tool_name: "echo".into(),
            content: vec![UserContentBlock::text("WORLD")],
            details: None,
            is_error: false,
            timestamp: now_ms(),
        }));
        let mut s2 = stream_antigravity_acp(&model, &ctx, &opts, Cancel::new());
        let mut turn2_msg = None;
        while let Some(ev) = s2.next().await {
            if let E::Done { message, .. } = ev {
                turn2_msg = Some(message);
            }
        }
        let m2 = turn2_msg.expect("turn 2 should finish with Done(Stop)");
        assert_eq!(m2.stop_reason, StopReason::Stop);
        assert_eq!(m2.text(), "Got: WORLD");
        assert_eq!(m2.usage.total_tokens, 15);
        close_bridges_for_session("test-bridge-sess");
    }
}

//! `/notify` 보고·건강·시험·복구 로직(원본 `sdk/bus/notification-service.ts`와 `sdk/bus/config.ts`).
//!
//! 설정은 전역 `config.yml`의 `notifications` 갈래만 본다(원본 `getNotificationSettingsSnapshot`은
//! 프로젝트 설정과 런타임 오버라이드를 경계 밖에 둔다). 비밀은 어디에도 쓰지 않는다: 토큰은 `mask_token`과
//! `token_fingerprint`만 밖으로 나가고 진단 문구는 `sanitize_provider_diagnostic`로 가린다.
//!
//! 원본의 네이티브 `exactUnlink` 교환은 없다. 여기서는 같은 조건 판정 뒤 보통 `unlink`로 지우므로
//! 분리·보류 결과(`detachedPath`·`retained*`)는 늘 비어 보고된다 — 대조 환경의 출력은 같다.
//! Discord·Slack의 실제 라이브 어댑터(탐침·전송)는 데몬이 없어 `runtime is not ready or attached.`에서
//! 먼저 멈추므로 이식하지 않는다(데몬이 있는 환경은 이 재구현에 존재하지 않는다).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// 원본 `telegram-daemon-contract.ts`의 `DAEMON_GENERATION`.
pub const DAEMON_GENERATION: u64 = 237;
/// 원본 `telegram-daemon-contract.ts`의 `SERVING_EPOCH`.
pub const SERVING_EPOCH: u64 = 88;
/// 원본 `chat-daemon-control.ts`의 `CHAT_DAEMON_GENERATIONS`.
#[allow(dead_code)]
pub const DISCORD_DAEMON_GENERATION: u64 = 93;
#[allow(dead_code)]
pub const SLACK_DAEMON_GENERATION: u64 = 100;
#[allow(dead_code)]
pub const CHAT_DAEMON_GENERATIONS: [(&str, u64); 2] = [
    ("discord", DISCORD_DAEMON_GENERATION),
    ("slack", SLACK_DAEMON_GENERATION),
];

/// 원본 `chatDaemonGeneration(kind)`.
#[allow(dead_code)]
pub fn chat_daemon_generation(kind: &str) -> Option<u64> {
    match kind {
        "discord" => Some(DISCORD_DAEMON_GENERATION),
        "slack" => Some(SLACK_DAEMON_GENERATION),
        _ => None,
    }
}

/// 원본 `daemon-paths.ts`의 `HEARTBEAT_TTL_MS`.
pub const HEARTBEAT_TTL_MS: u64 = 20_000;
/// 원본 `TRANSITION_MARKER_GRACE_MS = 3 * HEARTBEAT_TTL_MS`.
const TRANSITION_MARKER_GRACE_MS: u64 = 3 * HEARTBEAT_TTL_MS;
/// 원본 `NOTIFICATION_DEBRIS_MIN_AGE_MS`.
const NOTIFICATION_DEBRIS_MIN_AGE_MS: u64 = 60 * 60 * 1_000;
pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";

fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 원본 `defaultPidAlive`(`process.kill(pid, 0)`): 없으면 죽음, EPERM은 삶.
pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    gjc_sdk_state::process::pid_alive(pid as f64)
}

fn observe_incarnation_present(pid: i64) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    match gjc_sdk_state::process::observe_process_incarnation(pid as f64) {
        gjc_sdk_state::process::ProcessIncarnationObservation::Present(inc) => Some(inc),
        _ => None,
    }
}

// --- 설정 스냅샷(원본 `config.ts`의 `parseNotificationSettingsSnapshot`·`notificationConfigFromSnapshot`) ---

pub const PROVIDERS: [&str; 3] = ["telegram", "discord", "slack"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub path: String,
    pub code: &'static str,
}

fn add_issue(issues: &mut Vec<Issue>, path: &str, code: &'static str) {
    if !issues.iter().any(|i| i.path == path && i.code == code) {
        issues.push(Issue { path: path.to_string(), code });
    }
}

/// 원본 `NotificationConfig`.
#[derive(Debug, Clone, Default)]
pub struct NotificationConfig {
    pub enabled: bool,
    pub bot_token: Option<String>,
    pub chat_id: Option<String>,
    pub telegram_enabled: Option<bool>,
    /// 원본 `activation` 마커(파싱 검증만 하고 보고서에는 안 쓴다).
    pub telegram_activation: Option<Map<String, Value>>,
    pub discord: DiscordConfig,
    pub slack: SlackConfig,
    pub redact: bool,
    pub verbosity: String,
    /// 원본 필드 중 보고서가 안 쓰는 것(sessionScope·idleTimeoutMs·sound·btw·rich·richDraft·
    /// toolActivity·streaming·topics·authorizedUserId)은 파싱 이슈만 남기고 값은 싣지 않는다.
    pub provider_issues: BTreeMap<String, Vec<Issue>>,
}

#[derive(Debug, Clone, Default)]
pub struct DiscordConfig {
    pub enabled: Option<bool>,
    pub bot_token: Option<String>,
    pub application_id: Option<String>,
    pub guild_id: Option<String>,
    pub parent_channel_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SlackConfig {
    pub enabled: Option<bool>,
    pub bot_token: Option<String>,
    pub app_token: Option<String>,
    pub workspace_id: Option<String>,
    pub channel_id: Option<String>,
    pub authorized_user_id: Option<String>,
}

/// 원본 `notificationConfigurationError`: 스냅샷 경계 밖의 잘못된 컨테이너.
pub const CONFIGURATION_ERROR: &str = "gjc_notify_daemon_invalid_configuration";
/// 원본 `diagnosticNotificationConfig`가 거둔 예외 문구.
pub const CONFIG_UNAVAILABLE: &str = "Notification configuration is unavailable.";

/// `undefined`면 빈 객체, 객체면 그대로, 그 밖은 설정 오류(원본 `notificationObject`).
fn notification_object(value: Option<&Value>) -> Result<Map<String, Value>, String> {
    match value {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(CONFIGURATION_ERROR.to_string()),
    }
}

fn provider_object(value: Option<&Value>, path: &str, issues: &mut Vec<Issue>) -> Map<String, Value> {
    match value {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            add_issue(issues, path, "invalid_container");
            Map::new()
        }
    }
}

fn provider_string(container: &Map<String, Value>, key: &str, path: &str, issues: &mut Vec<Issue>) -> Option<String> {
    match container.get(key) {
        None => None,
        Some(v) => match v.as_str() {
            Some(s) if !s.trim().is_empty() => Some(s.to_string()),
            Some(_) => {
                add_issue(issues, path, "blank");
                None
            }
            None => {
                add_issue(issues, path, "wrong_type");
                None
            }
        },
    }
}

fn provider_bool(container: &Map<String, Value>, key: &str, path: &str, fallback: bool, issues: &mut Vec<Issue>) -> bool {
    match container.get(key) {
        None => fallback,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                add_issue(issues, path, "wrong_type");
                fallback
            }
        },
    }
}

fn provider_choice(container: &Map<String, Value>, key: &str, path: &str, fallback: &str, choices: &[&str], issues: &mut Vec<Issue>) -> String {
    match container.get(key) {
        None => fallback.to_string(),
        Some(v) => match v.as_str() {
            Some(s) if choices.contains(&s) => s.to_string(),
            _ => {
                add_issue(issues, path, "wrong_type");
                fallback.to_string()
            }
        },
    }
}

fn provider_enabled(container: &Map<String, Value>, path: &str, issues: &mut Vec<Issue>) -> Option<bool> {
    match container.get("enabled") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                add_issue(issues, path, "wrong_type");
                None
            }
        },
    }
}

/// 원본 `isTelegramActivationMarker`.
fn is_activation_marker(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    let state_ok = matches!(m.get("state").and_then(Value::as_str), Some("inactive" | "blocked"));
    let identity_ok = m.get("identity").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    let updated_ok = m.get("updatedAt").and_then(Value::as_str).is_some();
    let reason_ok = match m.get("reason") {
        None => true,
        Some(r) => matches!(r.as_str(), Some("saved_inactive" | "identity_mismatch")),
    };
    state_ok && identity_ok && updated_ok && reason_ok
}

/// 원본 `readTelegramActivationMarkers`.
fn read_activation_markers(value: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(obj) = value.and_then(Value::as_object) else { return out };
    for (identity, marker) in obj {
        if is_activation_marker(marker) && marker.get("identity").and_then(Value::as_str) == Some(identity.as_str()) {
            out.insert(identity.clone(), marker.clone());
        }
    }
    out
}

/// 원본 `providerActivation`: 정규화한 뒤 입력 키 수와 다르면 `contradictory`.
fn provider_activation(container: &Map<String, Value>, path: &str, issues: &mut Vec<Issue>) -> Option<Map<String, Value>> {
    let value = container.get("activation")?;
    let Some(raw) = value.as_object() else {
        add_issue(issues, path, "invalid_container");
        return None;
    };
    let safe = read_activation_markers(Some(value));
    if safe.len() != raw.len() {
        add_issue(issues, path, "contradictory");
    }
    if safe.is_empty() { None } else { Some(safe) }
}

/// 원본 `providerTopics`.
fn provider_topics(container: &Map<String, Value>, path: &str, issues: &mut Vec<Issue>) -> Option<String> {
    let topics = provider_object(container.get("topics"), path, issues);
    provider_string(&topics, "nameTemplate", &format!("{path}.nameTemplate"), issues)
}

fn add_missing_required(container: &Map<String, Value>, required: &[&str], base: &str, issues: &mut Vec<Issue>, explicitly_enabled: bool) {
    let any_present = required.iter().any(|k| container.contains_key(*k));
    if !any_present && !explicitly_enabled {
        return;
    }
    for key in required {
        if !container.contains_key(*key) {
            add_issue(issues, &format!("{base}.{key}"), "missing");
        }
    }
}

/// 원본 `notificationGlobalBoolean`·`notificationGlobalChoice`·`notificationIdleTimeoutMs`.
fn global_bool(value: Option<&Value>, fallback: bool) -> Result<bool, String> {
    match value {
        None => Ok(fallback),
        Some(v) => v.as_bool().ok_or_else(|| CONFIGURATION_ERROR.to_string()),
    }
}

fn global_choice(value: Option<&Value>, fallback: &str, choices: &[&str]) -> Result<String, String> {
    match value {
        None => Ok(fallback.to_string()),
        Some(v) => match v.as_str() {
            Some(s) if choices.contains(&s) => Ok(s.to_string()),
            _ => Err(CONFIGURATION_ERROR.to_string()),
        },
    }
}

/// 원본 `getNotificationConfig`: 전역 설정 루트(config.yml의 파싱 결과)에서 알림 설정을 읽는다.
/// 반환 오류는 `CONFIG_UNAVAILABLE`(원본 `diagnosticNotificationConfig`의 예외).
pub fn notification_config(global: &Value) -> Result<NotificationConfig, String> {
    parse_snapshot(global).map_err(|_| CONFIG_UNAVAILABLE.to_string())
}

/// 원본 `parseNotificationSettingsSnapshot` + `notificationConfigFromSnapshot`.
fn parse_snapshot(raw_config: &Value) -> Result<NotificationConfig, String> {
    let root = notification_object(Some(raw_config))?;
    let notifications = notification_object(root.get("notifications"))?;
    let mut tg_issues: Vec<Issue> = Vec::new();
    let mut dc_issues: Vec<Issue> = Vec::new();
    let mut sl_issues: Vec<Issue> = Vec::new();
    let telegram = provider_object(notifications.get("telegram"), "notifications.telegram", &mut tg_issues);
    let discord = provider_object(notifications.get("discord"), "notifications.discord", &mut dc_issues);
    let slack = provider_object(notifications.get("slack"), "notifications.slack", &mut sl_issues);
    // 아래 갈래들은 파싱 검증 이슈만 모은다(보고서 필드는 안 쓴다).
    let btw = provider_object(telegram.get("btw"), "notifications.telegram.btw", &mut tg_issues);
    let rich = provider_object(telegram.get("rich"), "notifications.telegram.rich", &mut tg_issues);
    let rich_draft = provider_object(telegram.get("richDraft"), "notifications.telegram.richDraft", &mut tg_issues);
    let tool_activity = provider_object(telegram.get("toolActivity"), "notifications.telegram.toolActivity", &mut tg_issues);
    let streaming = provider_object(telegram.get("streaming"), "notifications.telegram.streaming", &mut tg_issues);
    let activation = provider_activation(&telegram, "notifications.telegram.activation", &mut tg_issues);
    let daemon = notification_object(notifications.get("daemon"))?;
    let tg_enabled = provider_enabled(&telegram, "notifications.telegram.enabled", &mut tg_issues);
    let dc_enabled = provider_enabled(&discord, "notifications.discord.enabled", &mut dc_issues);
    let sl_enabled = provider_enabled(&slack, "notifications.slack.enabled", &mut sl_issues);
    add_missing_required(&telegram, &["botToken", "chatId"], "notifications.telegram", &mut tg_issues, tg_enabled == Some(true));
    add_missing_required(&discord, &["botToken", "applicationId", "guildId", "parentChannelId"], "notifications.discord", &mut dc_issues, dc_enabled == Some(true));
    add_missing_required(&slack, &["botToken", "appToken", "workspaceId", "channelId"], "notifications.slack", &mut sl_issues, sl_enabled == Some(true));

    let _ = provider_choice(&telegram, "sound", "notifications.telegram.sound", "all", &["all", "important", "none"], &mut tg_issues);
    let _ = provider_bool(&btw, "enabled", "notifications.telegram.btw.enabled", true, &mut tg_issues);
    let _ = provider_bool(&rich, "enabled", "notifications.telegram.rich.enabled", true, &mut tg_issues);
    let _ = provider_bool(&rich_draft, "enabled", "notifications.telegram.richDraft.enabled", false, &mut tg_issues);
    let _ = provider_bool(&tool_activity, "enabled", "notifications.telegram.toolActivity.enabled", false, &mut tg_issues);
    let _ = provider_bool(&streaming, "enabled", "notifications.telegram.streaming.enabled", true, &mut tg_issues);
    let _ = provider_topics(&telegram, "notifications.telegram.topics", &mut tg_issues);

    match daemon.get("idleTimeoutMs") {
        None => {}
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() && n > 0.0 => {}
            _ => return Err(CONFIGURATION_ERROR.to_string()),
        },
    };
    // 원본 `sessionScope`는 선택지 검증만 하고 쓰지 않는다.
    let _ = global_choice(notifications.get("sessionScope"), "all", &["all", "primary"])?;
    let mut provider_issues = BTreeMap::new();
    if !tg_issues.is_empty() {
        provider_issues.insert("telegram".to_string(), tg_issues);
    }
    if !dc_issues.is_empty() {
        provider_issues.insert("discord".to_string(), dc_issues);
    }
    if !sl_issues.is_empty() {
        provider_issues.insert("slack".to_string(), sl_issues);
    }
    let mut cfg = NotificationConfig {
        enabled: global_bool(notifications.get("enabled"), false)?,
        bot_token: None,
        chat_id: None,
        telegram_enabled: tg_enabled,
        discord: DiscordConfig { enabled: dc_enabled, ..Default::default() },
        slack: SlackConfig { enabled: sl_enabled, ..Default::default() },
        redact: global_bool(notifications.get("redact"), false)?,
        verbosity: global_choice(notifications.get("verbosity"), "lean", &["lean", "verbose"])?,
        provider_issues: provider_issues.clone(),
        ..Default::default()
    };
    // 문자열 갈래는 저장한 issues와 같은 검사를 다시 돌린다(원본은 한 번에 모은다).
    cfg.bot_token = provider_string(&telegram, "botToken", "notifications.telegram.botToken", provider_issues.entry("telegram".to_string()).or_default());
    cfg.chat_id = provider_string(&telegram, "chatId", "notifications.telegram.chatId", provider_issues.entry("telegram".to_string()).or_default());
    cfg.discord.bot_token = provider_string(&discord, "botToken", "notifications.discord.botToken", provider_issues.entry("discord".to_string()).or_default());
    cfg.discord.application_id = provider_string(&discord, "applicationId", "notifications.discord.applicationId", provider_issues.entry("discord".to_string()).or_default());
    cfg.discord.guild_id = provider_string(&discord, "guildId", "notifications.discord.guildId", provider_issues.entry("discord".to_string()).or_default());
    cfg.discord.parent_channel_id = provider_string(&discord, "parentChannelId", "notifications.discord.parentChannelId", provider_issues.entry("discord".to_string()).or_default());
    cfg.slack.bot_token = provider_string(&slack, "botToken", "notifications.slack.botToken", provider_issues.entry("slack".to_string()).or_default());
    cfg.slack.app_token = provider_string(&slack, "appToken", "notifications.slack.appToken", provider_issues.entry("slack".to_string()).or_default());
    cfg.slack.workspace_id = provider_string(&slack, "workspaceId", "notifications.slack.workspaceId", provider_issues.entry("slack".to_string()).or_default());
    cfg.slack.channel_id = provider_string(&slack, "channelId", "notifications.slack.channelId", provider_issues.entry("slack".to_string()).or_default());
    cfg.slack.authorized_user_id = provider_string(&slack, "authorizedUserId", "notifications.slack.authorizedUserId", provider_issues.entry("slack".to_string()).or_default());
    // 비어 들어간 갈래는 원본처럼 다시 지운다(providerIssuesSnapshot은 빈 갈래를 내지 않는다).
    provider_issues.retain(|_, v| !v.is_empty());
    cfg.provider_issues = provider_issues;
    cfg.telegram_activation = activation;
    Ok(cfg)
}

// --- 공급자 해석(원본 `resolveNotificationProvider` 일족) ---

#[derive(Debug, Clone, Default)]
pub struct ProviderResolution {
    pub configured: bool,
    pub quarantined: bool,
    pub desired_enabled: bool,
    pub desired_source: &'static str,
    pub effective_enabled: bool,
}

fn provider_required_fields<'a>(cfg: &'a NotificationConfig, provider: &str) -> Vec<(&'static str, Option<&'a String>)> {
    match provider {
        "telegram" => vec![("botToken", cfg.bot_token.as_ref()), ("chatId", cfg.chat_id.as_ref())],
        "discord" => vec![
            ("botToken", cfg.discord.bot_token.as_ref()),
            ("applicationId", cfg.discord.application_id.as_ref()),
            ("guildId", cfg.discord.guild_id.as_ref()),
            ("parentChannelId", cfg.discord.parent_channel_id.as_ref()),
        ],
        _ => vec![
            ("botToken", cfg.slack.bot_token.as_ref()),
            ("appToken", cfg.slack.app_token.as_ref()),
            ("workspaceId", cfg.slack.workspace_id.as_ref()),
            ("channelId", cfg.slack.channel_id.as_ref()),
        ],
    }
}

fn provider_optional_fields<'a>(cfg: &'a NotificationConfig, provider: &str) -> Vec<(&'static str, Option<&'a String>)> {
    if provider == "slack" { vec![("authorizedUserId", cfg.slack.authorized_user_id.as_ref())] } else { vec![] }
}

fn provider_config_enabled(cfg: &NotificationConfig, provider: &str) -> Option<bool> {
    match provider {
        "telegram" => cfg.telegram_enabled,
        "discord" => cfg.discord.enabled,
        _ => cfg.slack.enabled,
    }
}

/// 원본 `providerFacts`.
fn provider_facts(cfg: &NotificationConfig, provider: &str) -> (bool, bool, Vec<Issue>) {
    let required = provider_required_fields(cfg, provider);
    let optional = provider_optional_fields(cfg, provider);
    let mut issues = cfg.provider_issues.get(provider).cloned().unwrap_or_default();
    let any_required_present = required.iter().any(|(_, v)| v.is_some());
    let explicitly_enabled = provider_config_enabled(cfg, provider) == Some(true);
    for (key, value) in &required {
        let path = format!("notifications.{provider}.{key}");
        match value {
            None => {
                if any_required_present || explicitly_enabled {
                    issues.push(Issue { path, code: "missing" });
                }
            }
            Some(v) if v.trim().is_empty() => issues.push(Issue { path, code: "blank" }),
            _ => {}
        }
    }
    for (key, value) in &optional {
        if let Some(v) = value
            && v.trim().is_empty() {
                issues.push(Issue { path: format!("notifications.{provider}.{key}"), code: "blank" });
            }
    }
    // 원본 `uniqueProviderIssues`: 첫 등장 순서로 path+code 유일화.
    let mut unique: Vec<Issue> = Vec::new();
    for issue in issues {
        if !unique.iter().any(|u| u.path == issue.path && u.code == issue.code) {
            unique.push(issue);
        }
    }
    let configured = required.iter().all(|(_, v)| v.is_some_and(|s| !s.trim().is_empty()));
    let quarantined = unique.iter().any(|i| i.code != "missing");
    (configured, quarantined, unique)
}

pub fn is_provider_complete(cfg: &NotificationConfig, provider: &str) -> bool {
    provider_facts(cfg, provider).0
}

pub fn is_telegram_complete(cfg: &NotificationConfig) -> bool {
    is_provider_complete(cfg, "telegram")
}

/// 원본 `resolveNotificationProvider`(호출 쪽은 provider 이름을 이미 알고 이슈 목록은 격리 판정에만 쓰므로 둘 다 안 싣는다).
pub fn resolve_provider(cfg: &NotificationConfig, provider: &'static str) -> ProviderResolution {
    let (configured, quarantined, issues) = provider_facts(cfg, provider);
    let configured_enabled = provider_config_enabled(cfg, provider);
    let explicit_issue = issues.iter().any(|i| i.path == format!("notifications.{provider}.enabled"));
    let explicit = configured_enabled;
    let desired_source = if explicit.is_some() || explicit_issue { "explicit" } else { "legacy" };
    let desired_enabled = if explicit_issue { false } else { explicit.unwrap_or(configured && !quarantined) };
    ProviderResolution {
        configured,
        quarantined,
        desired_enabled,
        desired_source,
        effective_enabled: cfg.enabled && desired_enabled && configured && !quarantined,
    }
}

pub fn has_any_complete_provider(cfg: &NotificationConfig) -> bool {
    PROVIDERS.iter().any(|p| is_provider_complete(cfg, p))
}

pub fn has_any_effective_provider(cfg: &NotificationConfig) -> bool {
    PROVIDERS.iter().any(|p| resolve_provider(cfg, p).effective_enabled)
}

fn effective_providers(cfg: &NotificationConfig) -> Vec<&'static str> {
    PROVIDERS.iter().copied().filter(|p| resolve_provider(cfg, p).effective_enabled).collect()
}

/// 원본 `selectNotificationProvider`: 지정이 없으면 effective 공급자가 정확히 하나일 때만 고른다.
fn select_provider(cfg: &NotificationConfig, requested: Option<&'static str>) -> Option<&'static str> {
    if let Some(p) = requested {
        return Some(p);
    }
    let effective = effective_providers(cfg);
    if effective.len() == 1 { effective.first().copied() } else { None }
}

// --- 비밀 가림(원본 `maskToken`·`tokenFingerprint`·`sanitizeProviderDiagnostic`) ---

pub fn mask_token(token: Option<&str>) -> String {
    match token {
        None | Some("") => "(unset)".to_string(),
        Some(t) if t.chars().count() <= 4 => format!("…(len {})", t.chars().count()),
        Some(t) => format!("{}…(len {})", t.chars().take(4).collect::<String>(), t.chars().count()),
    }
}

pub fn token_fingerprint(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex.get(..12).unwrap_or(&hex).to_string()
}

/// 원본 `TELEGRAM_TOKEN_PATTERN`: `<6자 이상 숫자>:<20자 이상 base64url류>`를 가린다.
fn redact_token_shapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        // 후보 시작: 숫자 연속 6자 이상 + ':'
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let digits = i - start;
        if digits >= 6 && bytes.get(i) == Some(&b':') {
            let mut j = i + 1;
            while bytes.get(j).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-') {
                j += 1;
            }
            if j - (i + 1) >= 20 {
                out.push_str("<redacted>");
                i = j;
                continue;
            }
        }
        // 후보가 아니면 읽은 만큼(숫자 그룹 또는 한 문자) 그대로 옮긴다.
        if digits > 0 {
            if let Some(slice) = text.get(start..i) {
                out.push_str(slice);
            }
        } else {
            let ch_len = text.get(start..).and_then(|s| s.chars().next()).map(char::len_utf8).unwrap_or(1);
            if let Some(slice) = text.get(start..start + ch_len) {
                out.push_str(slice);
            }
            i = start + ch_len;
        }
    }
    out
}

/// 원본 `redactCrashSecrets`(`packages/utils/src/crash-redaction.ts`, `telegram-daemon-cli.ts:591`):
/// unhandled rejection 등 진단 로그에 실릴 수 있는 URL 자격증명·토큰·개인키를 가린다.
#[allow(dead_code)]
pub fn redact_crash_secrets(text: &str) -> String {
    let mut redacted = text.to_string();
    let rules: &[(&str, &str)] = &[
        (r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----", "«redacted-private-key»"),
        (r"(?i)(^|[^A-Za-z0-9+.-])([a-z][a-z0-9+.-]*://)[^/\s?#]*@", "${1}${2}«redacted-url-credential»@"),
        (r"(?i)(^|[^A-Za-z0-9_-])(?:Bearer|Basic|Token)\s+[A-Za-z0-9._~+/=-]{8,}", "${1}«redacted-auth»"),
        (r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b", "«redacted-jwt»"),
        (r"\bsk-[A-Za-z0-9_-]{8,}\b", "«redacted-api-key»"),
        (r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b", "«redacted-api-key»"),
        (r"\bhf_[A-Za-z0-9]{20,}\b", "«redacted-api-key»"),
        (r"\bgh[opsur]_[A-Za-z0-9]{16,}\b", "«redacted-github-token»"),
        (r"\bgithub_pat_[A-Za-z0-9_]{20,}\b", "«redacted-github-token»"),
        (r"\bxox[baprs]-[A-Za-z0-9-]{8,}\b", "«redacted-slack-token»"),
        (r"\bnpm_[A-Za-z0-9]{20,}\b", "«redacted-npm-token»"),
        (r"\bglpat-[A-Za-z0-9_-]{20,}\b", "«redacted-gitlab-token»"),
        (r"\b(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}\b", "«redacted-aws-key»"),
        (r"(^|[^A-Za-z0-9_-])AIza[0-9A-Za-z_-]{35}($|[^A-Za-z0-9_-])", "${1}«redacted-google-api-key»${2}"),
    ];
    for &(pattern, replacement) in rules {
        if let Ok(re) = regex::Regex::new(pattern) {
            redacted = re.replace_all(&redacted, replacement).into_owned();
        }
    }
    redact_token_shapes(&redacted)
}

/// 원본 `sanitizeDiagnostic(text, token?)`.
pub fn sanitize_diagnostic(text: &str, token: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(t) = token.map(str::trim).filter(|t| !t.is_empty()) {
        out = out.replace(t, "<redacted>");
    }
    redact_token_shapes(&out)
}

/// 원본 `sanitizeProviderDiagnostic`: 네 공급자 토큰·그 지문을 다 가린 뒤 토큰 형태를 한 번 더 가린다.
pub fn sanitize_provider_diagnostic(text: &str, cfg: &NotificationConfig, extra_token: Option<&str>) -> String {
    let mut tokens: Vec<String> = [
        cfg.bot_token.clone(),
        cfg.discord.bot_token.clone(),
        cfg.slack.bot_token.clone(),
        cfg.slack.app_token.clone(),
        extra_token.map(str::to_string),
    ]
    .into_iter()
    .flatten()
    .map(|t| t.trim().to_string())
    .filter(|t| !t.is_empty())
    .collect();
    let mut secrets: Vec<String> = tokens.clone();
    secrets.extend(tokens.drain(..).map(|t| token_fingerprint(&t)));
    secrets.sort_by_key(|b| std::cmp::Reverse(b.len()));
    let mut detail = text.to_string();
    for secret in &secrets {
        detail = detail.replace(secret.as_str(), "<redacted>");
    }
    sanitize_diagnostic(&detail, None)
}

// --- status 보고서(원본 `buildNotificationStatusReport`·`formatNotificationStatusReport`) ---

fn adapter_lines(name: &'static str, cfg: &NotificationConfig, token: Option<&String>, channel: Option<&String>) -> Vec<String> {
    let r = resolve_provider(cfg, name);
    vec![
        format!("  {name}.configured: {}", if r.configured { "yes" } else { "no" }),
        format!("  {name}.needsRepair: {}", if r.quarantined { "yes" } else { "no" }),
        format!("  {name}.desired: {} ({})", if r.desired_enabled { "on" } else { "off" }, r.desired_source),
        format!("  {name}.effective: {}", if r.effective_enabled { "yes" } else { "no" }),
        format!("  {name}.botToken: {}", mask_token(token.map(String::as_str))),
        format!("  {name}.destination: {}", channel.map(String::as_str).unwrap_or("(unset)")),
    ]
}

/// 원본 `formatNotificationStatusReport`: 사람이 읽는 줄(비밀 없음).
pub fn format_status_report(cfg: &NotificationConfig) -> String {
    let yes_no = |v: bool| if v { "yes" } else { "no" };
    let mut lines = vec![
        "Notifications".to_string(),
        format!("  enabled: {}", cfg.enabled),
        format!("  any provider effective: {}", yes_no(has_any_effective_provider(cfg))),
        format!("  any provider complete: {}", yes_no(has_any_complete_provider(cfg))),
        format!("  redact: {}", cfg.redact),
        format!("  verbosity: {}", cfg.verbosity),
    ];
    lines.extend(adapter_lines("telegram", cfg, cfg.bot_token.as_ref(), cfg.chat_id.as_ref()));
    let fp = cfg.bot_token.as_ref().filter(|t| !t.trim().is_empty()).map(|t| token_fingerprint(t));
    lines.push(format!("  telegram.fingerprint: {}", fp.unwrap_or_else(|| "(unset)".to_string())));
    lines.extend(adapter_lines("discord", cfg, cfg.discord.bot_token.as_ref(), cfg.discord.parent_channel_id.as_ref()));
    lines.extend(adapter_lines("slack", cfg, cfg.slack.bot_token.as_ref(), cfg.slack.channel_id.as_ref()));
    lines.join("\n")
}

// --- 데몬 경로(원본 `daemonPaths`) ---

#[derive(Debug, Clone)]
pub struct DaemonPaths {
    pub dir: PathBuf,
    pub lock: PathBuf,
    pub state: PathBuf,
    pub heartbeat: PathBuf,
    pub steal: PathBuf,
}

pub fn daemon_paths(agent_dir: &Path) -> DaemonPaths {
    let dir = agent_dir.join("notifications");
    DaemonPaths {
        lock: dir.join("telegram-daemon.lock"),
        state: dir.join("telegram-daemon.state.json"),
        heartbeat: dir.join("telegram-daemon.heartbeat.json"),
        steal: dir.join("telegram-daemon.steal"),
        dir,
    }
}

/// 원본 `endpointDir(stateRoot)`.
pub fn endpoint_dir(state_root: &Path) -> PathBuf {
    state_root.join("sdk")
}

// --- 엔드포인트 분류(원본 `classifyNotificationEndpoint` 일족) ---

#[derive(Debug)]
pub enum EndpointClassification {
    Endpoint { session_id: String, pid: Option<i64>, stale: bool, liveness: &'static str },
    NonEndpoint,
    Unreadable,
}

const LIFECYCLE_ARTIFACT_RE: &[&str] = &[".lifecycle.json", ".lifecycle.ready.json"];

fn is_canonical_lifecycle_name(name: &str) -> bool {
    if LIFECYCLE_ARTIFACT_RE.iter().any(|s| name.ends_with(s)) {
        return true;
    }
    // `^.+\.lifecycle\.failure\.[A-Za-z0-9._-]{1,128}\.json$`
    let Some(rest) = name.strip_suffix(".json") else { return false };
    let Some(mid) = rest.split(".lifecycle.failure.").nth(1) else { return false };
    !mid.is_empty() && mid.len() <= 128 && mid.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        && !rest.split(".lifecycle.failure.").next().unwrap_or_default().is_empty()
}

/// 원본 `isLifecycleArtifact`.
fn is_lifecycle_artifact(rec: &Map<String, Value>) -> bool {
    let effect_marker = rec.get("pid").and_then(Value::as_i64).is_some_and(|p| p > 0)
        && rec.get("effectMarker").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && rec.get("incarnation").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    if effect_marker && rec.len() == 3 {
        return true;
    }
    effect_marker
        && rec.get("phase").and_then(Value::as_str).is_some()
        && rec.get("reason").and_then(Value::as_str).is_some()
        && rec.get("message").and_then(Value::as_str).is_some()
        && rec.get("rollback").is_some_and(|v| v.is_object())
}

const UUID_PATTERN: &str = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";

fn debris_transition_quarantine(name: &str) -> bool {
    regex_match(&format!("^transition-{UUID_PATTERN}$"), name)
}
fn debris_endpoint_quarantine(name: &str) -> bool {
    regex_match(&format!("^\\.gjc-delete-notification-endpoint-{UUID_PATTERN}\\.json$"), name)
}
fn debris_unlink_placeholder(name: &str) -> bool {
    name.starts_with(".gjc-exact-unlink-placeholder-")
}
fn debris_staging_tmp(name: &str) -> Option<u64> {
    // `\.([0-9]{1,10})\.[0-9]{1,16}\.[a-z0-9]{1,24}\.tmp$` — 첫 그룹(작성자 pid)만 돌려준다.
    let stem = name.strip_suffix(".tmp")?;
    let mut it = stem.rsplitn(3, '.');
    let rand = it.next()?;
    let epoch = it.next()?;
    let pid_str = it.next()?;
    if pid_str.is_empty() || pid_str.len() > 10 || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if epoch.is_empty() || epoch.len() > 16 || !epoch.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if rand.is_empty() || rand.len() > 24 || !rand.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return None;
    }
    pid_str.parse().ok()
}

fn regex_match(pattern: &str, text: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|re| re.is_match(text))
}

fn is_native_exchange_debris_name(name: &str) -> bool {
    debris_endpoint_quarantine(name) || debris_unlink_placeholder(name)
}

/// 원본 `isEndpointRecordForFile`.
fn is_endpoint_record_for_file(name: &str, rec: &Map<String, Value>) -> bool {
    if is_lifecycle_artifact(rec) || !matches!(rec.get("url"), Some(Value::String(_))) || !matches!(rec.get("token"), Some(Value::String(_))) {
        return false;
    }
    if !is_native_exchange_debris_name(name) {
        return true;
    }
    // 격리 이름표만으로는 부스러기가 아니라는 증거가 필요하다: 기록된 sessionId가 파일명과 같을 때만 끝점이다.
    match rec.get("sessionId") {
        None => true,
        Some(Value::String(sid)) => sid == name.strip_suffix(".json").unwrap_or(name),
        _ => false,
    }
}

/// 원본 `notificationEndpointLiveness`.
fn endpoint_liveness(pid: Option<i64>, stale: bool) -> &'static str {
    if stale {
        return "dead";
    }
    match pid {
        None => "unknown",
        Some(p) if pid_alive(p) => "live",
        Some(_) => "dead",
    }
}

/// 원본 `classifyNotificationEndpoint`(파일 본문만; 삭제용 inode identity는 여기선 안 쓴다).
pub fn classify_endpoint_file(path: &Path) -> EndpointClassification {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
    let raw = match fs::read(path) {
        Ok(b) => b,
        Err(_) => {
            return if is_canonical_lifecycle_name(&name) { EndpointClassification::NonEndpoint } else { EndpointClassification::Unreadable };
        }
    };
    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => {
            return if is_native_exchange_debris_name(&name) { EndpointClassification::NonEndpoint } else { EndpointClassification::Unreadable };
        }
    };
    let Some(rec) = parsed.as_object() else { return EndpointClassification::NonEndpoint };
    if name == "broker.json" {
        return EndpointClassification::NonEndpoint;
    }
    if !is_endpoint_record_for_file(&name, rec) {
        return EndpointClassification::NonEndpoint;
    }
    let session_id = rec
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| name.strip_suffix(".json").unwrap_or(&name).to_string());
    let pid = rec.get("pid").and_then(Value::as_i64).filter(|p| *p > 0);
    let stale = rec.get("stale").and_then(Value::as_bool) == Some(true);
    EndpointClassification::Endpoint { session_id, pid, stale, liveness: endpoint_liveness(pid, stale) }
}

/// 원본 `listEndpointFiles`: `.json`이고 `broker.json`이 아닌 것. 읽기 실패는 빈 목록.
fn list_endpoint_files(dir: &Path) -> Vec<String> {
    match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| n.ends_with(".json") && n != "broker.json")
            .collect(),
        Err(_) => Vec::new(),
    }
}

// --- 데몬 상태(원본 `parseDaemonState`·`readOwnerFreshnessSnapshot`) ---

/// 원본 `NormalizedDaemonState`.
#[derive(Debug, Clone, Default)]
pub struct NormalizedDaemonState {
    pub pid: i64,
    pub owner_id: String,
    pub incarnation: Option<String>,
    pub acquisition_id: Option<String>,
    pub ownership_phase: Option<String>,
    pub token_fingerprint: Option<String>,
    pub chat_id: Option<String>,
    pub heartbeat_at: Option<f64>,
    pub stopped_at: Option<f64>,
    pub stop_cause: Option<String>,
    pub generation: Option<u64>,
    /// "missing" | "valid" | "invalid"
    pub generation_status: &'static str,
    pub serving_epoch: Option<u64>,
    /// 원본 `DaemonState`의 잔여 모양 검증 결과(`hasSafeDaemonStateShape`).
    pub safe_shape: bool,
}

fn non_negative(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0)
}

fn safe_pos_int(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64).filter(|n| *n > 0)
}

/// 원본 `TelegramDaemonStopCause` 닫힌 어휘(`telegram-daemon.ts`, #7890 `unhandled_rejection` 포함).
#[allow(dead_code)]
pub const TELEGRAM_DAEMON_STOP_CAUSES: [&str; 9] = [
    "stop",
    "reload",
    "signal",
    "idle_timeout",
    "ownership_loss",
    "startup_failed",
    "unexpected_exception",
    "unhandled_rejection",
    "postmortem",
];

/// 원본 `isTelegramDaemonStopCause`.
#[allow(dead_code)]
pub fn is_telegram_daemon_stop_cause(value: &str) -> bool {
    TELEGRAM_DAEMON_STOP_CAUSES.contains(&value)
}

fn canonical_stop_cause(value: &str) -> Option<&'static str> {
    TELEGRAM_DAEMON_STOP_CAUSES.iter().copied().find(|c| *c == value)
}

fn is_stop_cause(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).and_then(canonical_stop_cause).map(str::to_string)
}

/// 원본 `markDaemonOwnerStopped`의 stopCause 선택(`telegram-daemon.ts:3001-3002`, #7890):
/// 기존 기록이 유효하면 보존하고, 아니면 호출자가 기록한 유효 원인(`unhandled_rejection` 등), 둘 다 없으면 `"postmortem"`.
#[allow(dead_code)]
pub fn resolve_daemon_stop_cause(existing: Option<&str>, candidate: Option<&str>) -> &'static str {
    existing
        .and_then(canonical_stop_cause)
        .or_else(|| candidate.and_then(canonical_stop_cause))
        .unwrap_or("postmortem")
}

/// 원본 `markDaemonOwnerStopped`(`telegram-daemon.ts:2970-3017`):
/// 소유자 정체(ownerId·acquisitionId·pid·generation·incarnation)와 소유 잠금이 일치할 때만
/// `stoppedAt`과 `stopCause`(`unhandled_rejection` 포함)를 원자적으로 기록한다.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn mark_daemon_owner_stopped(
    paths: &DaemonPaths,
    owner_id: &str,
    acquisition_id: Option<&str>,
    pid: Option<i64>,
    generation: Option<u64>,
    stop_cause: Option<&str>,
    now: Option<u64>,
    read_incarnation: impl FnOnce(i64) -> Option<String>,
) -> bool {
    let Some(mut state) = read_daemon_state_raw(&paths.state) else {
        return false;
    };
    if !has_safe_daemon_state_shape(&state) || state.contains_key("stoppedAt") {
        return false;
    }
    let expected_acquisition = acquisition_id.unwrap_or(owner_id);
    let expected_pid = match pid.or_else(|| state.get("pid").and_then(Value::as_i64)) {
        Some(p) if p > 0 => p,
        _ => return false,
    };
    let current_incarnation = read_incarnation(expected_pid);
    if state.get("ownerId").and_then(Value::as_str) != Some(owner_id)
        || state.get("acquisitionId").and_then(Value::as_str) != Some(expected_acquisition)
        || state.get("pid").and_then(Value::as_i64) != Some(expected_pid)
        || generation.is_some_and(|g| state.get("generation").and_then(Value::as_u64) != Some(g))
        || !is_process_incarnation(current_incarnation.as_deref())
        || state.get("incarnation").and_then(Value::as_str) != current_incarnation.as_deref()
    {
        return false;
    }
    let lock = read_ownership_lock(&paths.lock);
    if !lock_matches_state(&lock, &state) {
        return false;
    }
    let resolved_cause = resolve_daemon_stop_cause(state.get("stopCause").and_then(Value::as_str), stop_cause);
    let stopped_at = now.unwrap_or_else(now_ms);
    state.insert("stoppedAt".into(), json!(stopped_at));
    state.insert("stopCause".into(), json!(resolved_cause));
    let serialized = match serde_json::to_string_pretty(&Value::Object(state.clone())) {
        Ok(s) => format!("{s}\n"),
        Err(_) => return false,
    };
    if gjc_sdk_state::durability::write_atomic(&paths.state, &serialized).is_err() {
        return false;
    }
    // 소유자 마커가 있으면 최선으로 제거한다(실패해도 stop 기록은 이미 확정됨).
    let marker_id = state.get("acquisitionId").and_then(Value::as_str).unwrap_or(owner_id);
    let safe_id: String = marker_id.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    if !safe_id.is_empty() {
        let marker = paths.dir.join("owners").join(format!("{safe_id}.json"));
        let _ = fs::remove_file(marker);
    }
    true
}

/// 원본 `isProcessIncarnation`(`linux:`/`darwin:`/`windows:` 형태).
pub fn is_process_incarnation(v: Option<&str>) -> bool {
    v.is_some_and(gjc_sdk_state::process::is_process_incarnation)
}

/// 원본 `hasSafeDaemonStateShape`.
fn has_safe_daemon_state_shape(rec: &Map<String, Value>) -> bool {
    let pos = |k: &str| safe_pos_int(rec.get(k)).is_some();
    pos("pid")
        && rec.get("ownerId").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && match rec.get("acquisitionId") {
            None => true,
            Some(v) => v.as_str().is_some_and(|s| !s.is_empty()),
        }
        && match rec.get("ownershipPhase") {
            None => true,
            Some(v) => matches!(v.as_str(), Some("provisional" | "ready" | "retired")),
        }
        && rec.get("tokenFingerprint").and_then(Value::as_str).is_some()
        && rec.get("chatId").and_then(Value::as_str).is_some()
        && rec.get("startedAt").and_then(Value::as_i64).is_some()
        && rec.get("heartbeatAt").and_then(Value::as_i64).is_some()
        && is_process_incarnation(rec.get("incarnation").and_then(Value::as_str))
        && match rec.get("launcherPid") {
            None => true,
            Some(v) => v.as_i64().is_some_and(|n| n > 0),
        }
        && rec.get("version").and_then(Value::as_i64) == Some(1)
        && match rec.get("generation") {
            None => true,
            Some(v) => v.as_u64().is_some_and(|n| n > 0),
        }
        && match rec.get("stoppedAt") {
            None => true,
            Some(v) => v.as_i64().is_some(),
        }
        && is_stop_cause_opt(rec.get("stopCause"))
        && match rec.get("servingEpoch") {
            None => true,
            Some(v) => v.as_u64().is_some_and(|n| n > 0),
        }
}

fn is_stop_cause_opt(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(v) => is_stop_cause(Some(v)).is_some() && v.is_string(),
    }
}

/// 원본 `parseDaemonState`: pid·ownerId만 필수다.
fn parse_daemon_state(raw: &Value) -> Option<NormalizedDaemonState> {
    let rec = raw.as_object()?;
    let pid = safe_pos_int(rec.get("pid"))?;
    let owner_id = rec.get("ownerId").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
    let generation = rec.get("generation").and_then(Value::as_u64);
    let generation_status = if !rec.contains_key("generation") {
        "missing"
    } else if generation.is_none() {
        "invalid"
    } else {
        "valid"
    };
    Some(NormalizedDaemonState {
        pid,
        owner_id,
        incarnation: rec.get("incarnation").and_then(Value::as_str).map(str::to_string),
        acquisition_id: rec.get("acquisitionId").and_then(Value::as_str).map(str::to_string),
        ownership_phase: rec.get("ownershipPhase").and_then(Value::as_str).map(str::to_string),
        token_fingerprint: rec.get("tokenFingerprint").and_then(Value::as_str).map(str::to_string),
        chat_id: rec.get("chatId").and_then(Value::as_str).map(str::to_string),
        heartbeat_at: non_negative(rec.get("heartbeatAt")),
        stopped_at: non_negative(rec.get("stoppedAt")),
        stop_cause: is_stop_cause(rec.get("stopCause")),
        generation,
        generation_status,
        serving_epoch: rec.get("servingEpoch").and_then(Value::as_u64),
        safe_shape: has_safe_daemon_state_shape(rec),
    })
}

/// 원본 `readDaemonStateFile`: 읽기·파싱 실패는 `None`.
fn read_daemon_state_file(file: &Path) -> Option<NormalizedDaemonState> {
    let raw = fs::read_to_string(file).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    parse_daemon_state(&value)
}

/// 원본 `DaemonState` 전체(세이프 모양이 아니어도 보존): snapshot.state.
fn read_daemon_state_raw(file: &Path) -> Option<Map<String, Value>> {
    let raw = fs::read_to_string(file).ok()?;
    serde_json::from_str::<Value>(&raw).ok()?.as_object().cloned()
}

/// 원본 `OwnershipLockRead`(읽는 판정만 남기고 원본의 mtime·pid·startedAt 메타는 싣지 않는다).
#[derive(Debug)]
enum OwnershipLock {
    Missing,
    Malformed,
    /// 빈 파일(v010) — 원본은 소유 증명으로 쓰지 않고 전이 잠금 경쟁만 알린다.
    V010,
    /// 정규 JSON인데 incarnation이 없는 옛 소유 잠금.
    Legacy,
    /// pid·incarnation·ownerId·acquisitionId·startedAt이 모두 온전한 잠금.
    Valid { pid: i64, incarnation: String, owner_id: Option<String>, acquisition_id: Option<String> },
}

/// 원본 `readOwnershipLock`.
fn read_ownership_lock(file: &Path) -> OwnershipLock {
    let raw = match fs::read_to_string(file) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return OwnershipLock::Missing,
        Err(_) => return OwnershipLock::Missing,
    };
    if raw.is_empty() {
        let is_size_zero = fs::metadata(file).map(|m| m.len() == 0).unwrap_or(false);
        return if is_size_zero { OwnershipLock::V010 } else { OwnershipLock::Malformed };
    }
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        let pid = safe_pos_int(value.get("pid"));
        let started = value.get("startedAt").and_then(Value::as_i64);
        if let (Some(pid), Some(_started_at)) = (pid, started) {
            if let Some(inc) = value.get("incarnation").and_then(Value::as_str).filter(|i| is_process_incarnation(Some(i))) {
                return OwnershipLock::Valid {
                    pid,
                    incarnation: inc.to_string(),
                    owner_id: value.get("ownerId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
                    acquisition_id: value.get("acquisitionId").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
                };
            }
            return OwnershipLock::Legacy;
        }
    }
    OwnershipLock::Malformed
}

/// 원본 `ownershipLockMatchesState`(정규 `DaemonState` 대상).
fn lock_matches_state(lock: &OwnershipLock, state_raw: &Map<String, Value>) -> bool {
    let OwnershipLock::Valid { pid, incarnation, owner_id, acquisition_id, .. } = lock else { return false };
    *pid == state_raw.get("pid").and_then(Value::as_i64).unwrap_or(-1)
        && owner_id.as_deref() == state_raw.get("ownerId").and_then(Value::as_str)
        && acquisition_id.as_deref() == state_raw.get("acquisitionId").and_then(Value::as_str)
        && Some(incarnation.as_str()) == state_raw.get("incarnation").and_then(Value::as_str)
}

/// 원본 `ownerTagFromState`.
fn owner_tag_from_state(state: &Map<String, Value>) -> Option<(i64, String, String, String)> {
    if !has_safe_daemon_state_shape(state) || state.contains_key("stoppedAt") {
        return None;
    }
    let owner_id = state.get("ownerId").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let acquisition_id = state.get("acquisitionId").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let pid = state.get("pid").and_then(Value::as_i64).filter(|p| *p > 0)?;
    let incarnation = state.get("incarnation").and_then(Value::as_str)?.to_string();
    Some((pid, incarnation, owner_id.to_string(), acquisition_id.to_string()))
}

/// 원본 `hasParentDaemonStateShape`의 정확한 키 집합 검사.
fn is_legacy_parent_state(state: &Map<String, Value>) -> bool {
    const V010: &[&str] = &["pid", "ownerId", "tokenFingerprint", "chatId", "startedAt", "heartbeatAt", "version"];
    const V010_G3: &[&str] = &["pid", "ownerId", "tokenFingerprint", "chatId", "startedAt", "heartbeatAt", "version", "generation"];
    let keys: Vec<&str> = state.keys().map(String::as_str).collect();
    let shape = safe_pos_int(state.get("pid")).is_some()
        && state.get("ownerId").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && state.get("tokenFingerprint").and_then(Value::as_str).is_some()
        && state.get("chatId").and_then(Value::as_str).is_some()
        && state.get("startedAt").and_then(Value::as_i64).is_some()
        && state.get("heartbeatAt").and_then(Value::as_i64).is_some()
        && state.get("version").and_then(Value::as_i64) == Some(1)
        && !state.contains_key("incarnation")
        && !state.contains_key("acquisitionId")
        && !state.contains_key("ownershipPhase")
        && !state.contains_key("launcherPid");
    if !shape {
        return false;
    }
    keys == V010 || (state.get("generation").and_then(Value::as_u64) == Some(3) && keys == V010_G3)
}

/// 원본 `OwnerFreshnessSnapshot`.
/// 원본 `OwnerFreshnessSnapshot`(읽는 필드만 남긴다 — 소유자 태그는 내부 판정에만 쓴다).
#[derive(Debug, Default)]
pub struct OwnerSnapshot {
    pub effective_heartbeat_at: Option<f64>,
    pub attached_endpoints: Option<i64>,
    /// 원본 `DaemonState` 원문(`parseDaemonState`에 넘긴다).
    pub state: Option<Map<String, Value>>,
}

fn sidecar_matches(sidecar: &Map<String, Value>, tag: &(i64, String, String, String)) -> bool {
    sidecar.get("pid").and_then(Value::as_i64) == Some(tag.0)
        && is_process_incarnation(sidecar.get("incarnation").and_then(Value::as_str))
        && sidecar.get("incarnation").and_then(Value::as_str) == Some(tag.1.as_str())
        && sidecar.get("ownerId").and_then(Value::as_str) == Some(tag.2.as_str())
        && sidecar.get("acquisitionId").and_then(Value::as_str) == Some(tag.3.as_str())
        && sidecar.get("heartbeatAt").and_then(Value::as_i64).is_some()
        && match sidecar.get("attachedEndpoints") {
            None => true,
            Some(v) => v.as_i64().is_some_and(|n| n >= 0),
        }
}

/// 원본 `readOwnerFreshnessSnapshot`. 읽기 오류는 올리지 않는다(원본은 fs 오류를 던지고 health가 warn으로 낮춘다).
pub fn read_owner_snapshot(paths: &DaemonPaths) -> Result<OwnerSnapshot, io::Error> {
    let state = read_daemon_state_raw(&paths.state);
    let legacy_embedded = state.as_ref().is_some_and(is_legacy_parent_state);
    let tag = state.as_ref().and_then(owner_tag_from_state);
    let lock = read_ownership_lock(&paths.lock);
    let owner_tag = tag.as_ref().filter(|_| state.as_ref().is_some_and(|s| lock_matches_state(&lock, s))).cloned();
    if legacy_embedded {
        return Ok(OwnerSnapshot {
            effective_heartbeat_at: state.as_ref().and_then(|s| non_negative(s.get("heartbeatAt"))),
            attached_endpoints: None,
            state,
        });
    }
    let sidecar = read_daemon_state_raw(&paths.heartbeat);
    let reread_state = read_daemon_state_raw(&paths.state);
    let reread_lock = read_ownership_lock(&paths.lock);
    let reread_tag = reread_state.as_ref().and_then(owner_tag_from_state);
    // 원본 `stableTag`: 태그가 있고 재읽기 태그와 잠금이 모두 같은지(stable).
    let stable_tag = owner_tag
        .as_ref()
        .and_then(|t| reread_tag.as_ref().filter(|_| reread_state.as_ref().is_some_and(|s| lock_matches_state(&reread_lock, s))).map(|_| t.clone()));
    let matching_sidecar = stable_tag
        .as_ref()
        .and_then(|t| sidecar.as_ref().filter(|sc| sidecar_matches(sc, t)).cloned());
    // 원본: `stableTag?.stable ? matchingSidecar?.heartbeatAt ?? reread.state?.heartbeatAt : undefined`.
    let effective_heartbeat_at = stable_tag.as_ref().and_then(|_| {
        matching_sidecar
            .as_ref()
            .and_then(|sc| non_negative(sc.get("heartbeatAt")))
            .or_else(|| reread_state.as_ref().and_then(|s| non_negative(s.get("heartbeatAt"))))
    });
    let attached = matching_sidecar
        .as_ref()
        .and_then(|sc| sc.get("attachedEndpoints").and_then(Value::as_i64).filter(|n| *n >= 0));
    // 원본이 돌려주는 `state`는 재읽기가 아니라 첫 읽기 결과다.
    Ok(OwnerSnapshot { effective_heartbeat_at, attached_endpoints: attached, state })
}

/// 원본 `daemonGenerationRelation`.
fn generation_relation(state: Option<&NormalizedDaemonState>) -> &'static str {
    let Some(s) = state else { return "unknown" };
    match s.generation_status {
        "missing" => "pre_generation",
        "invalid" => "unknown",
        _ => match s.generation.unwrap_or(0).cmp(&DAEMON_GENERATION) {
            std::cmp::Ordering::Less => "older",
            std::cmp::Ordering::Equal => "current",
            std::cmp::Ordering::Greater => "newer",
        },
    }
}

/// 원본 `ownerIdentityMatches`.
fn owner_identity_matches(state: &NormalizedDaemonState, fingerprint: &str, chat_id: &str) -> bool {
    state.token_fingerprint.as_deref() == Some(fingerprint) && state.chat_id.as_deref() == Some(chat_id)
}

/// 원본 `ownerProvenanceMatches`.
fn owner_provenance_matches(state: &NormalizedDaemonState) -> bool {
    let current = observe_incarnation_present(state.pid);
    is_process_incarnation(state.incarnation.as_deref())
        && current.as_deref().is_some_and(|c| is_process_incarnation(Some(c)))
        && current.as_deref() == state.incarnation.as_deref()
}

/// 원본 `isFreshLiveOwner`.
fn is_fresh_live_owner(state: Option<&NormalizedDaemonState>, now: u64, fingerprint: &str, chat_id: &str, effective_heartbeat_at: Option<f64>) -> bool {
    let Some(s) = state else { return false };
    let heartbeat = effective_heartbeat_at.or(s.heartbeat_at);
    heartbeat.is_some()
        && s.safe_shape
        && s.stopped_at.is_none()
        && owner_identity_matches(s, fingerprint, chat_id)
        && heartbeat.is_some_and(|h| (now as f64 - h) <= HEARTBEAT_TTL_MS as f64)
        && pid_alive(s.pid)
        && owner_provenance_matches(s)
}

/// 원본 `isCurrentCompatibleOwner`.
fn is_current_compatible_owner(state: Option<&NormalizedDaemonState>, now: u64, fingerprint: &str, chat_id: &str, effective_heartbeat_at: Option<f64>) -> bool {
    is_fresh_live_owner(state, now, fingerprint, chat_id, effective_heartbeat_at)
        && state.is_some_and(|s| {
            s.ownership_phase.as_deref() == Some("ready")
                && s.acquisition_id.as_deref().is_some_and(|a| !a.is_empty())
                && s.generation == Some(DAEMON_GENERATION)
                && s.serving_epoch == Some(SERVING_EPOCH)
        })
}

/// 원본 `TelegramDaemonController.status().health`: "running"일 때만 providerRuntimeStatus "ready".
fn telegram_daemon_health(cfg: &NotificationConfig, paths: &DaemonPaths, now: u64) -> &'static str {
    if !is_telegram_complete(cfg) {
        return "not_configured";
    }
    let snapshot = read_owner_snapshot(paths).unwrap_or_default();
    let state = snapshot.state.as_ref().and_then(|raw| parse_daemon_state(&Value::Object(raw.clone())));
    let Some(s) = &state else { return "stopped" };
    if s.stopped_at.is_some() || !pid_alive(s.pid) {
        return "stopped";
    }
    let fingerprint = token_fingerprint(cfg.bot_token.as_deref().unwrap_or_default());
    if is_current_compatible_owner(Some(s), now, &fingerprint, cfg.chat_id.as_deref().unwrap_or_default(), snapshot.effective_heartbeat_at) {
        "running"
    } else {
        "stale"
    }
}

// --- health(원본 `checkNotificationHealth`·`formatNotificationHealthReport`) ---

/// 원본 `probeTelegramReachability`(REST-only 탐침; `apiBase` 주입 가능 — 시험은 모의 서버).
fn probe_telegram(http: &dyn gjc_session::model_manager::Http, api_base: &str, token: &str) -> (bool, String) {
    let url = format!("{}/bot{}/getMe", api_base.trim_end_matches('/'), token);
    let headers = [("content-type".to_string(), "application/json".to_string())];
    match http.post(&url, &headers, b"{}", Duration::from_secs(15), Some(64 * 1024)) {
        Ok(resp) => {
            let payload: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
            if (200..300).contains(&resp.status) && payload.get("ok").and_then(Value::as_bool) == Some(true) {
                match payload.pointer("/result/username").and_then(Value::as_str) {
                    Some(u) => (true, format!("reachable as @{u}")),
                    None => (true, "reachable".to_string()),
                }
            } else {
                let detail = payload
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Telegram getMe failed (HTTP {})", resp.status));
                (false, detail)
            }
        }
        Err(e) => (false, e),
    }
}

/// 원본 `checkNotificationHealth` + `formatNotificationHealthReport`.
/// `probe`가 켜지고 telegram이 완비면 실제 getMe를 날린다(외부망; 그 밖의 공급자는 구성만 본다).
pub fn health_report(
    cfg: &NotificationConfig,
    state_root: &Path,
    agent_dir: &Path,
    provider_arg: Option<&'static str>,
    probe: bool,
    http: &dyn gjc_session::model_manager::Http,
    api_base: &str,
) -> String {
    let now = now_ms();
    let paths = daemon_paths(agent_dir);
    let provider = select_provider(cfg, provider_arg);
    let resolution = provider.map(|p| resolve_provider(cfg, p));
    let configured = resolution.as_ref().map(|r| r.configured).unwrap_or_else(|| has_any_complete_provider(cfg));
    let telegram_configured = is_telegram_complete(cfg);
    let mut checks: Vec<(&'static str, &'static str, String)> = Vec::new();

    if let (Some(p), Some(r)) = (provider, resolution.as_ref()) {
        if r.quarantined {
            checks.push(("config", "error", format!("{p} configuration needs repair")));
        } else if !r.configured {
            checks.push(("config", "warn", format!("{p} is not fully configured")));
        } else if !r.desired_enabled {
            checks.push(("intent", "warn", format!("{p} desired intent is off")));
        } else if !r.effective_enabled {
            checks.push(("config", "warn", format!("{p} is not effective while the global master is off")));
        } else {
            checks.push(("config", "ok", format!("{p} is effective")));
        }
    } else if !cfg.enabled {
        checks.push(("config", "warn", "notifications are disabled (notifications.enabled=false)".to_string()));
    } else if !configured {
        checks.push(("config", "warn", "no notification adapter is fully configured".to_string()));
    } else {
        let eff = effective_providers(cfg);
        if provider.is_none() && eff.is_empty() {
            checks.push(("config", "warn", "no configured provider currently has desired intent enabled".to_string()));
        } else if provider.is_none() && eff.len() > 1 {
            checks.push(("selection", "warn", "select a provider because multiple providers are effective".to_string()));
        } else {
            checks.push(("config", "ok", "enabled with one configured adapter".to_string()));
        }
    }

    // 데몬 소유 기록.
    let snapshot = read_owner_snapshot(&paths).unwrap_or_default();
    let state = snapshot.state.as_ref().and_then(|raw| parse_daemon_state(&Value::Object(raw.clone())));
    let heartbeat_at = snapshot.effective_heartbeat_at;
    let daemon_present = state.is_some();
    let daemon_alive = state.as_ref().is_some_and(|s| pid_alive(s.pid));
    let heartbeat_fresh = heartbeat_at.is_some_and(|h| (now as f64 - h) <= HEARTBEAT_TTL_MS as f64);
    let fingerprint = cfg.bot_token.as_deref().filter(|t| !t.trim().is_empty()).map(token_fingerprint);
    let identity_matches = state.is_some()
        && telegram_configured
        && fingerprint.as_deref().is_some_and(|fp| state.as_ref().and_then(|s| s.token_fingerprint.clone()).as_deref() == Some(fp))
        && state.as_ref().and_then(|s| s.chat_id.clone()).as_deref() == cfg.chat_id.as_deref();
    let daemon_stopped = state.as_ref().is_some_and(|s| s.stopped_at.is_some());
    let attached_endpoints = snapshot.attached_endpoints;
    let gen_relation = generation_relation(state.as_ref());
    let daemon_pid = state.as_ref().map(|s| s.pid).unwrap_or_default();
    let stop_cause = state.as_ref().and_then(|s| s.stop_cause.clone()).unwrap_or_else(|| "unknown".to_string());

    if provider.is_none() || provider == Some("telegram") {
        if state.is_none() {
            checks.push(("daemon", "ok", "no daemon ownership record (none running)".to_string()));
        } else if !daemon_alive {
            let lock_present = fs::read_dir(&paths.dir)
                .map(|rd| rd.filter_map(|e| e.ok()).any(|e| e.file_name() == "telegram-daemon.lock"))
                .unwrap_or(false);
            if lock_present {
                checks.push(("daemon", "warn", format!("daemon owner pid {daemon_pid} is not alive; run recovery to clear the stale lock (stop cause: {stop_cause})")));
            } else {
                checks.push(("daemon", "warn", format!("daemon owner pid {daemon_pid} is not alive; no lock present (stop cause: {stop_cause})")));
            }
        } else if daemon_stopped {
            checks.push(("daemon", "warn", format!("daemon is stopped (stop cause: {stop_cause})")));
        } else if !heartbeat_fresh {
            checks.push(("daemon", "warn", format!("daemon pid {daemon_pid} heartbeat is stale")));
        } else if telegram_configured && !identity_matches {
            checks.push(("daemon", "warn", "a live daemon owns a different bot token or chat id".to_string()));
        } else if telegram_configured && !daemon_stopped && gen_relation != "current" {
            let generation = state.as_ref().and_then(|s| s.generation).map(|g| g.to_string()).unwrap_or_else(|| "unknown".to_string());
            checks.push((
                "daemon",
                "warn",
                format!("daemon pid {daemon_pid} serves generation {generation} but this build attaches only to generation {DAEMON_GENERATION}; it cannot attach a session transport — inspect daemon lifecycle status before attempting recovery"),
            ));
        } else {
            checks.push(("daemon", "ok", format!("daemon pid {daemon_pid} alive with a fresh heartbeat")));
        }
    }

    // 세션 끝점 스캔.
    let dir = endpoint_dir(state_root);
    let files = list_endpoint_files(&dir);
    let (mut live, mut dead, mut unknown, mut unreadable) = (0usize, 0usize, 0usize, 0usize);
    for name in &files {
        match classify_endpoint_file(&dir.join(name)) {
            EndpointClassification::Endpoint { liveness, .. } => match liveness {
                "live" => live += 1,
                "dead" => dead += 1,
                _ => unknown += 1,
            },
            EndpointClassification::Unreadable => unreadable += 1,
            EndpointClassification::NonEndpoint => {}
        }
    }
    let total = live + dead + unknown + unreadable;

    if provider.is_none() || provider == Some("telegram") {
        if dead > 0 || unreadable > 0 {
            checks.push(("endpoints", "warn", format!("{dead} dead / {unreadable} unreadable of {total} endpoint file(s); run recovery")));
        } else {
            checks.push(("endpoints", "ok", format!("{live} live, {unknown} unverified endpoint file(s)")));
        }
        if telegram_configured && daemon_present && daemon_alive && heartbeat_fresh && identity_matches && !daemon_stopped && total == 0 {
            checks.push((
                "local_endpoint",
                "warn",
                "No local notification endpoint for this working directory. In this GJC terminal run /notify on; if it does not report notifications enabled, start a new local GJC session. Do not re-pair Telegram.".to_string(),
            ));
        }
        if telegram_configured && daemon_present && daemon_alive && heartbeat_fresh && identity_matches && !daemon_stopped && total > 0 && attached_endpoints == Some(0) {
            checks.push(("endpoint_attachment", "warn", format!("{total} endpoint file(s) registered but daemon pid {daemon_pid} reports 0 attached session(s); the daemon cannot deliver to any registered endpoint")));
        }
    }

    // 선택적 REST 탐침.
    if probe {
        match (provider, resolution.as_ref()) {
            (None, _) => {
                checks.push(("reachability", "error", "provider selection required".to_string()));
            }
            (Some(p), Some(r)) if !r.configured || r.quarantined => {
                checks.push(("reachability", "error", format!("{p} is unavailable")));
            }
            (Some(p), _) => {
                let result = if p == "telegram" && is_telegram_complete(cfg) {
                    probe_telegram(http, api_base, cfg.bot_token.as_deref().unwrap_or_default())
                } else {
                    (false, format!("{p} configuration is unavailable."))
                };
                let detail = sanitize_provider_diagnostic(&result.1, cfg, None);
                checks.push(("reachability", if result.0 { "ok" } else { "error" }, format!("{p}: {detail}")));
            }
        }
    }

    let overall = checks.iter().fold("ok", |acc, (_, level, _)| {
        let rank = |l: &str| match l {
            "error" => 2,
            "warn" => 1,
            _ => 0,
        };
        if rank(level) >= rank(acc) { level } else { acc }
    });
    let icon = |l: &str| match l {
        "ok" => "[ok]",
        "warn" => "[warn]",
        _ => "[error]",
    };
    let mut lines = vec![format!("Notification health: {}", overall.to_uppercase())];
    for (name, level, detail) in &checks {
        lines.push(format!("  {} {name}: {detail}", icon(level)));
    }
    lines.join("\n")
}

// --- test(원본 `sendNotificationTest`·`formatNotificationTestResult`) ---

/// 원본 `sendNotificationTest`. `runtime_ready`는 선택 공급자의 데몬이 "running"인지(원본
/// `providerRuntimeStatus`: `status.health === "running" ? "ready" : "inactive"`).
/// 실제 전송은 telegram 완비+데몬 준비됨일 때만 일어난다.
pub fn send_test(
    cfg: &NotificationConfig,
    provider_arg: Option<&'static str>,
    message: Option<&str>,
    agent_dir: &Path,
    http: &dyn gjc_session::model_manager::Http,
    api_base: &str,
) -> String {
    let now = now_ms();
    let provider = select_provider(cfg, provider_arg);
    let Some(provider) = provider else {
        let detail = if effective_providers(cfg).is_empty() {
            "No notification provider is effective. Configure and enable one provider first."
        } else {
            "Multiple notification providers are effective; select one with --provider."
        };
        return format!("Notification test (unselected): FAILED — {detail}");
    };
    let resolution = resolve_provider(cfg, provider);
    if !resolution.effective_enabled {
        let detail = if resolution.quarantined {
            format!("{provider} configuration needs repair.")
        } else {
            format!("{provider} is unavailable because configuration, desired intent, or the global master is off.")
        };
        return format!("Notification test ({provider}): FAILED — {detail}");
    }
    // 데몬 런타임 준비 검사.
    let ready = if provider == "telegram" {
        telegram_daemon_health(cfg, &daemon_paths(agent_dir), now) == "running"
    } else {
        // discord·slack 데몬은 이 재구현에 없어 늘 준비되지 않았다(원본도 데몬이 없으면 inactive).
        false
    };
    if !ready {
        return format!("Notification test ({provider}): FAILED — {provider} runtime is not ready or attached.");
    }
    let text = message.unwrap_or("GJC notifications test message. If you can read this, delivery works.");
    if provider == "telegram" && is_telegram_complete(cfg) {
        let url = format!("{}/bot{}/sendMessage", api_base.trim_end_matches('/'), cfg.bot_token.as_deref().unwrap_or_default());
        let body = json!({"chat_id": cfg.chat_id.as_deref().unwrap_or_default(), "text": text}).to_string();
        let headers = [("content-type".to_string(), "application/json".to_string())];
        let chat_id = cfg.chat_id.as_deref().unwrap_or_default();
        return match http.post(&url, &headers, body.as_bytes(), Duration::from_secs(15), Some(64 * 1024)) {
            Ok(resp) => {
                let payload: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                let message_id = payload.pointer("/result/message_id").and_then(Value::as_i64);
                if (200..300).contains(&resp.status) && payload.get("ok").and_then(Value::as_bool) == Some(true) && message_id.is_some() {
                    format!("Notification test (telegram): OK — delivered to chat {chat_id}")
                } else {
                    let uncertain = (200..300).contains(&resp.status) && payload.get("ok").and_then(Value::as_bool) != Some(false);
                    let detail = if uncertain {
                        "Telegram may have accepted the message but returned no usable message receipt.".to_string()
                    } else {
                        payload
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("Telegram sendMessage failed (HTTP {})", resp.status))
                    };
                    let mark = if uncertain { "UNCERTAIN" } else { "FAILED" };
                    format!("Notification test (telegram): {mark} — {}", sanitize_provider_diagnostic(&detail, cfg, None))
                }
            }
            Err(e) => format!("Notification test (telegram): UNCERTAIN — {}", sanitize_provider_diagnostic(&e, cfg, None)),
        };
    }
    format!("Notification test ({provider}): FAILED — {provider} configuration is unavailable.")
}

// --- recovery(원본 `recoverNotifications`·`formatNotificationRecoveryReport`) ---

/// 원본 `DaemonTransitionLock`(derive 대신 `json!`로 직렬화한다 — 이 크레이트는 serde derive를 안 쓴다).
#[derive(Debug, Clone)]
struct TransitionLock {
    pid: i64,
    incarnation: String,
    created_at: f64,
    token: String,
}

impl TransitionLock {
    fn to_json(&self) -> String {
        json!({"pid": self.pid, "incarnation": self.incarnation, "createdAt": self.created_at, "token": self.token}).to_string()
    }
}

fn is_transition_lock(v: &Value) -> bool {
    v.get("pid").and_then(Value::as_i64).is_some_and(|p| p > 0)
        && v.get("incarnation").and_then(Value::as_str).is_some()
        && v.get("createdAt").and_then(Value::as_f64).is_some()
        && v.get("token").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// 원본 `acquireDaemonTransitionLock`: O_EXCL 단일 쓰기로 마커를 예약한다.
fn acquire_transition(path: &Path, lock: &TransitionLock) -> io::Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(format!("{}\n", lock.to_json()).as_bytes())
}

fn read_transition_marker(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn transition_marker_matches(marker: &Value, lock: &TransitionLock) -> bool {
    is_transition_lock(marker)
        && marker.get("pid").and_then(Value::as_i64) == Some(lock.pid)
        && marker.get("incarnation").and_then(Value::as_str) == Some(lock.incarnation.as_str())
        && marker.get("token").and_then(Value::as_str) == Some(lock.token.as_str())
}

/// 원본 `acquireDaemonTransitionLock`의 재시도 묶음(정리→재시도 한 번).
fn acquire_transition_with_retry(path: &Path, lock: &TransitionLock, detach_stale: &dyn Fn() -> bool) -> Option<TransitionLock> {
    if acquire_transition(path, lock).is_ok() {
        return Some(lock.clone());
    }
    let _ = detach_stale();
    acquire_transition(path, lock).ok().map(|_| lock.clone())
}

/// 원본 `detachStaleTransitionMarker`: 죽은 소유자의 유효 마커만 grace 뒤에 분리한다.
fn detach_stale_transition_marker(path: &Path, now: u64) -> bool {
    let Some(marker) = read_transition_marker(path) else { return false };
    if !is_transition_lock(&marker) {
        return false;
    }
    let pid = marker.get("pid").and_then(Value::as_i64).unwrap_or(-1);
    if pid_alive(pid) {
        return false;
    }
    let current = observe_incarnation_present(pid);
    if let (Some(recorded), Some(cur)) = (marker.get("incarnation").and_then(Value::as_str), current.as_deref())
        && is_process_incarnation(Some(recorded)) && is_process_incarnation(Some(cur)) && recorded == cur {
            return false;
        }
    if marker.get("incarnation").and_then(Value::as_str).is_some_and(|i| !is_process_incarnation(Some(i))) {
        return false;
    }
    let created = marker.get("createdAt").and_then(Value::as_f64).unwrap_or(0.0);
    let age = now as f64 - created;
    if !(age.is_finite() && age > TRANSITION_MARKER_GRACE_MS as f64) {
        return false;
    }
    fs::remove_file(path).is_ok()
}

/// 원본 `removeDeadOwnerLock`의 결과.
enum DeadOwnerOutcome {
    Cleared,
    Contended,
    Superseded,
    NowAlive,
    UnlinkFailed,
}

/// 원본 `removeDeadOwnerLock`: steal 전이 잠금 아래에서 소유자를 다시 확인하고 죽은 소유자의 잠금만 지운다.
fn remove_dead_owner_lock(paths: &DaemonPaths, expected: &NormalizedDaemonState, now: u64) -> DeadOwnerOutcome {
    let self_incarnation = observe_incarnation_present(std::process::id() as i64);
    let Some(incarnation) = self_incarnation.filter(|i| is_process_incarnation(Some(i.as_str()))) else {
        return DeadOwnerOutcome::Contended;
    };
    let token = format!("{}-{:x}", std::process::id(), now_ms());
    let candidate = TransitionLock { pid: std::process::id() as i64, incarnation, created_at: now as f64, token };
    let transition = acquire_transition_with_retry(&paths.steal, &candidate, &|| detach_stale_transition_marker(&paths.steal, now));
    let Some(transition) = transition else {
        return DeadOwnerOutcome::Contended;
    };
    let result = (|| {
        let current = read_daemon_state_file(&paths.state);
        let Some(current) = current else {
            return DeadOwnerOutcome::Superseded;
        };
        if current.owner_id != expected.owner_id || current.pid != expected.pid {
            return DeadOwnerOutcome::Superseded;
        }
        if pid_alive(current.pid) {
            return DeadOwnerOutcome::NowAlive;
        }
        // 예약이 아직 같은 마커를 쥐고 있는지 확인한 뒤 지운다.
        let held = read_transition_marker(&paths.steal).is_some_and(|m| transition_marker_matches(&m, &transition));
        if !held {
            return DeadOwnerOutcome::Contended;
        }
        if exact_unlink(&paths.lock) {
            DeadOwnerOutcome::Cleared
        } else {
            DeadOwnerOutcome::UnlinkFailed
        }
    })();
    // 마커를 해제한다(같은 마커일 때만).
    if read_transition_marker(&paths.steal).is_some_and(|m| transition_marker_matches(&m, &transition)) {
        let _ = fs::remove_file(&paths.steal);
    }
    result
}

/// 원본 `sweepNotificationDebris` 한 디렉터리.
fn sweep_debris(dir: &Path, now: u64, removed: &mut Vec<String>, kept: &mut usize, failures: &mut usize) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let staging_pid = debris_staging_tmp(&name);
        let placeholder = debris_unlink_placeholder(&name);
        let quarantine_like = debris_transition_quarantine(&name) || debris_endpoint_quarantine(&name) || placeholder;
        if staging_pid.is_none() && !quarantine_like {
            continue;
        }
        let file = dir.join(&name);
        // 하나의 스냅샷이 나이·정합·삭제 대상을 모두 정한다.
        let Ok(meta) = fs::metadata(&file) else {
            *failures += 1;
            continue;
        };
        if !meta.is_file() {
            *failures += 1;
            continue;
        }
        if debris_endpoint_quarantine(&name) {
            // 유효한 끝점 내용이면 basename 힌트보다 우선해 둔다.
            if let Ok(raw) = fs::read(&file)
                && let Ok(v) = serde_json::from_slice::<Value>(&raw)
                    && v.as_object().is_some_and(|rec| is_endpoint_record_for_file(&name, rec)) {
                        *kept += 1;
                        continue;
                    }
        }
        let mtime_ms = meta.modified().ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
        let older_than_min_age = now.saturating_sub(mtime_ms) > NOTIFICATION_DEBRIS_MIN_AGE_MS;
        let dead_writer = staging_pid.is_some_and(|pid| pid > 0 && !pid_alive(pid as i64));
        if !dead_writer && !older_than_min_age {
            *kept += 1;
            continue;
        }
        if placeholder && meta.len() > 0 {
            *kept += 1;
            continue;
        }
        if unlink_exact(&file) {
            removed.push(name.clone());
        } else {
            *failures += 1;
        }
    }
    true
}
/// 원본 `fs.exactUnlink`: 네이티브 교환은 대상을 지우고 `.gjc-delete-notification-endpoint-<uuid>.json`
/// 빈 마커를 같은 디렉터리에 남긴다(실측에서도 크기 0으로 남아 다음 sweep이 부스러기 후보로 센다).
/// `fs.unlinkExact`(부스러기용)는 `.gjc-direct-unlink-<uuid>` 마커를 남긴다(부스러기 이름이 아니라 sweep이 안 잡는다).
fn exact_unlink(file: &Path) -> bool {
    marker_unlink(file, ".gjc-delete-notification-endpoint-", ".json")
}

fn unlink_exact(file: &Path) -> bool {
    marker_unlink(file, ".gjc-direct-unlink-", "")
}

fn marker_unlink(file: &Path, prefix: &str, suffix: &str) -> bool {
    match fs::remove_file(file) {
        Ok(()) => {
            if let Some(parent) = file.parent() {
                let marker = parent.join(format!("{prefix}{}{suffix}", uuid::Uuid::new_v4()));
                let _ = fs::OpenOptions::new().write(true).create_new(true).open(&marker);
            }
            true
        }
        Err(_) => false,
    }
}

/// 원본 `recoverNotifications` + `formatNotificationRecoveryReport`.
pub fn recovery_report(cfg: &NotificationConfig, state_root: &Path, agent_dir: &Path) -> String {
    let _ = cfg;
    let now = now_ms();
    let dir = endpoint_dir(state_root);
    let files = list_endpoint_files(&dir);
    let mut removed: Vec<(String, Option<i64>, &'static str)> = Vec::new();
    let mut kept = 0usize;
    let mut unreadable = 0usize;
    for name in &files {
        let file = dir.join(name);
        match classify_endpoint_file(&file) {
            EndpointClassification::NonEndpoint => {}
            EndpointClassification::Unreadable => unreadable += 1,
            EndpointClassification::Endpoint { session_id, pid, stale, liveness } => {
                if liveness != "dead" {
                    kept += 1;
                    continue;
                }
                if exact_unlink(&file) {
                    removed.push((session_id, pid, if stale { "stale-flag" } else { "dead-pid" }));
                } else {
                    kept += 1;
                }
            }
        }
    }

    // 데몬 잠금.
    let paths = daemon_paths(agent_dir);
    let daemon_files: Vec<String> = fs::read_dir(&paths.dir)
        .map(|rd| rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().to_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let has_lock = daemon_files.iter().any(|n| n == "telegram-daemon.lock");
    let state = read_daemon_state_file(&paths.state);
    let (action, detail, blocking_reason, marker_age_ms, force_command) = match &state {
        None => {
            if has_lock {
                ("orphan-lock-left", "daemon lock present without an ownership record; left untouched to protect a starting owner".to_string(), None, None, None)
            } else {
                ("none", "no daemon ownership record".to_string(), None, None, None)
            }
        }
        Some(s) if pid_alive(s.pid) => ("left-active", format!("live daemon owned by pid {} left untouched", s.pid), None, None, None),
        Some(s) if !has_lock => ("none", format!("dead owner pid {} recorded but no lock present", s.pid), None, None, None),
        Some(s) => {
            let outcome = remove_dead_owner_lock(&paths, s, now);
            match outcome {
                DeadOwnerOutcome::Cleared => ("cleared-dead-owner-lock", format!("cleared lock of dead owner pid {}", s.pid), None, None, None),
                DeadOwnerOutcome::NowAlive => ("left-active", format!("owner pid {} became live during recovery; lock left untouched", s.pid), None, None, None),
                DeadOwnerOutcome::Superseded => ("owner-superseded", "a new daemon owner took over during recovery; lock left untouched".to_string(), None, None, None),
                DeadOwnerOutcome::Contended => {
                    let marker_age = fs::metadata(&paths.steal).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| now.saturating_sub(d.as_millis() as u64));
                    (
                        "left-contended",
                        "recovery blocked by transition marker; lock left untouched".to_string(),
                        Some("transition-marker-unavailable-or-contended"),
                        marker_age,
                        Some("gjc notify recovery --force-daemon-lock"),
                    )
                }
                DeadOwnerOutcome::UnlinkFailed => ("orphan-lock-left", format!("could not remove lock of dead owner pid {}", s.pid), None, None, None),
            }
        }
    };

    // 부스러기 쓸기(끝점 디렉터리와 데몬 디렉터리).
    let mut debris_removed: Vec<String> = Vec::new();
    let mut debris_kept = 0usize;
    let mut debris_failures = 0usize;
    let mut debris_scan_failed = false;
    for sweep_dir in std::collections::BTreeSet::from([dir.clone(), paths.dir.clone()]) {
        if !sweep_debris(&sweep_dir, now, &mut debris_removed, &mut debris_kept, &mut debris_failures) {
            debris_scan_failed = true;
        }
    }

    let scanned = removed.len() + kept + unreadable;
    let mut lines = vec!["Notification recovery".to_string()];
    lines.push(format!(
        "  endpoints: scanned {scanned}, removed {}, kept {kept}, unreadable {unreadable}, detached 0, retained successors 0, retained placeholders 0, retained unknown 0",
        removed.len()
    ));
    for (sid, pid, reason) in &removed {
        lines.push(format!("    - removed {sid} (pid {}, {reason})", pid.map(|p| p.to_string()).unwrap_or_else(|| "?".to_string())));
    }
    lines.push(format!("  debris: removed {}, kept {debris_kept}, failed {debris_failures}{}", debris_removed.len(), if debris_scan_failed { ", scan failed" } else { "" }));
    lines.push(format!("  daemon: {action} — {detail}"));
    if let Some(reason) = blocking_reason {
        lines.push(format!("    - blocking reason: {reason}"));
    }
    if let Some(age) = marker_age_ms {
        lines.push(format!("    - transition marker age: {age}ms"));
    }
    if let Some(cmd) = force_command {
        lines.push(format!("    - safe escape: {cmd}"));
    }
    lines.join("\n")
}

// --- 인자 해석(원본 `parseSubcommand`·`parseNotifyServiceArgs`) ---

/// 원본 `parseSubcommand`: 첫 공백에서 verb(소문자)·rest로 나눈다.
pub fn parse_subcommand(input: &str) -> (String, String) {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    match trimmed.split_once(|c: char| c.is_whitespace()) {
        None => (trimmed.to_lowercase(), String::new()),
        Some((verb, rest)) => (verb.to_lowercase(), rest.trim().to_string()),
    }
}

pub fn is_notification_provider(v: &str) -> bool {
    matches!(v, "telegram" | "discord" | "slack")
}

pub enum NotifyServiceArgs {
    Args { provider: Option<&'static str>, probe: bool, message: Option<String> },
    Error(String),
}

/// 원본 `parseNotifyServiceArgs`.
pub fn parse_notify_service_args(input: &str, allow_message: bool) -> NotifyServiceArgs {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut provider: Option<&'static str> = None;
    let mut probe = false;
    let mut message: Vec<&str> = Vec::new();
    let mut i = 0;
    while let Some(&token) = tokens.get(i) {
        if token == "--probe" {
            if allow_message {
                return NotifyServiceArgs::Error("--probe is valid only for /notify health.".to_string());
            }
            probe = true;
            i += 1;
            continue;
        }
        if token == "--provider" || token.starts_with("--provider=") {
            let value = if token == "--provider" {
                i += 1;
                tokens.get(i).copied()
            } else {
                token.strip_prefix("--provider=")
            };
            let valid = value.filter(|v| is_notification_provider(v));
            match valid {
                None => {
                    return NotifyServiceArgs::Error("--provider must be telegram, discord, or slack.".to_string());
                }
                Some(v) => {
                    let v: &'static str = match v {
                        "telegram" => "telegram",
                        "discord" => "discord",
                        _ => "slack",
                    };
                    if provider.is_some() && provider != Some(v) {
                        return NotifyServiceArgs::Error("Conflicting notification providers were supplied.".to_string());
                    }
                    provider = Some(v);
                    i += 1;
                    continue;
                }
            }
        }
        if provider.is_none() && message.is_empty() && is_notification_provider(token) {
            provider = Some(match token {
                "telegram" => "telegram",
                "discord" => "discord",
                _ => "slack",
            });
            i += 1;
            continue;
        }
        if token.starts_with("--") {
            return NotifyServiceArgs::Error(format!("Unknown notification option: {token}"));
        }
        message.push(token);
        i += 1;
    }
    if !allow_message && !message.is_empty() {
        return NotifyServiceArgs::Error("Health accepts only a provider and --probe.".to_string());
    }
    NotifyServiceArgs::Args { provider, probe, message: if message.is_empty() { None } else { Some(message.join(" ")) } }
}

// --- 원격 생애주기 응답 서식 & 안정 발행 ID(원본 `lifecycle-commands.ts`·`chat-daemon-runtime.ts`) ---

/// 원본 `lifecycle-commands.ts`의 `case "live_session"`: 보유 중 세션 안내를 `⏳ <msg>`로 서식화한다.
#[allow(dead_code)]
pub fn format_live_session_error(message: &str) -> String {
    format!("\u{23f3} {message}")
}

/// 원본 `formatLifecycleOutcome`(`sdk/bus/lifecycle-commands.ts:299-361`).
#[allow(dead_code)]
pub fn format_lifecycle_outcome(response: &Value, verb: Option<&str>) -> String {
    let kind = response.get("type").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "session_create_response" => {
            let sid = response.get("sessionId").and_then(Value::as_str).unwrap_or_default();
            return format!("\u{1f680} Launching session {sid} through SDK core. It will appear once ready — check /session_recent.");
        }
        "session_close_response" => {
            let sid = response.get("sessionId").and_then(Value::as_str).unwrap_or_default();
            return format!("\u{2705} Closed session {sid} (history preserved \u{2014} you can resume it later).");
        }
        "session_resume_response" => {
            let sid = response.get("sessionId").and_then(Value::as_str).unwrap_or_default();
            return if response.get("mode").and_then(Value::as_str) == Some("reattached") {
                format!("\u{2705} Reattached to live session {sid}.")
            } else {
                format!("\u{1f680} Resuming session {sid} from saved history through SDK core — check /session_recent.")
            };
        }
        "session_lifecycle_error" => {}
        _ => return "Unknown lifecycle response.".to_string(),
    }
    let reason = response.get("reason").and_then(Value::as_str).unwrap_or_default();
    let message = response.get("message").and_then(Value::as_str).unwrap_or_default();
    if reason == "ambiguous_target"
        && let Some(candidates) = response.get("candidates").and_then(Value::as_array)
        && !candidates.is_empty()
    {
        let list: Vec<String> = candidates
            .iter()
            .map(|c| {
                let sid = c.get("sessionId").and_then(Value::as_str).unwrap_or_default();
                match c.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                    Some(p) => format!("\u{2022} {sid} ({p})"),
                    None => format!("\u{2022} {sid}"),
                }
            })
            .collect();
        return format!("\u{2753} Multiple sessions match \u{2014} reply with the exact id:\n{}", list.join("\n"));
    }
    match reason {
        "unauthorized" => "\u{26d4} Not authorized for session lifecycle commands.".to_string(),
        "rate_limited" => "\u{23f3} Too many create requests \u{2014} please wait a bit and try again.".to_string(),
        "duplicate_conflict" => "\u{26a0}\u{fe0f} That command id was already used for a different request; send a fresh command.".to_string(),
        "invalid_target" => format!("\u{26a0}\u{fe0f} Invalid target. {message}"),
        "spawn_failed" => "\u{26a0}\u{fe0f} The session failed to start. Nothing was left running.".to_string(),
        "discovery_timeout" | "readiness_timeout" => "\u{23f3} The session did not become ready in time. It may still be starting \u{2014} check /session_recent.".to_string(),
        "worktree_preparation_timeout" => "\u{23f3} Worktree preparation exceeded its deadline before the session host was spawned.".to_string(),
        "dependency_preparation_timeout" => "\u{23f3} Dependency preparation exceeded its deadline before the session host was spawned.".to_string(),
        "close_refused" => "\u{26a0}\u{fe0f} Close refused: that session is not GJC-managed or did not match.".to_string(),
        "not_found" => "\u{2753} No matching session was found.".to_string(),
        "live_session" => format_live_session_error(message),
        "unsupported_platform" => "Remote session lifecycle is unavailable on this psmux host because GJC cannot prove immutable session identity. No lifecycle action was performed. Use a local GJC terminal with a supported tmux provider.".to_string(),
        "terminal_uncertain" => {
            if message.to_ascii_lowercase().contains("in progress") {
                return "\u{23f3} That request is already in progress \u{2014} hold on.".to_string();
            }
            match verb {
                Some("session_create") => "\u{26a0}\u{fe0f} Create outcome uncertain. The session may already be starting \u{2014} check /session_recent before retrying to avoid starting it twice.".to_string(),
                Some("session_close") => "\u{26a0}\u{fe0f} Close outcome uncertain. The session may already be closed \u{2014} check /session_recent before retrying.".to_string(),
                Some("session_resume") => "\u{26a0}\u{fe0f} Resume outcome uncertain. The session may already be reattached or restarting \u{2014} check /session_recent before retrying.".to_string(),
                _ => "\u{26a0}\u{fe0f} Outcome uncertain. Check /session_recent before retrying.".to_string(),
            }
        }
        _ => format!("\u{26a0}\u{fe0f} {reason}: {message}"),
    }
}

/// 원본 `chat-daemon-runtime.ts:735`: `session_ready` 재전송 멱등 발행 ID.
#[allow(dead_code)]
pub fn stable_session_ready_publication_id(publication_id: Option<&str>, session_id: &str, generation: u64) -> String {
    match publication_id.filter(|id| !id.is_empty()) {
        Some(id) => id.to_string(),
        None => format!("session-ready:{session_id}:{generation}"),
    }
}

/// 원본 `chat-daemon-runtime.ts:769-773`: 알림 재전송 멱등 발행 ID.
#[allow(dead_code)]
pub fn stable_notification_publication_id(publication_id: Option<&str>, session_id: &str, generation: u64, seq: Option<u64>) -> Option<String> {
    if let Some(id) = publication_id.filter(|id| !id.is_empty()) {
        return Some(id.to_string());
    }
    seq.map(|s| format!("{session_id}:{generation}:{s}"))
}

// --- Telegram 정리 영수증 상한(원본 `telegram-daemon.ts` #7866, `ca31291fff`) ---

#[allow(dead_code)]
pub const TELEGRAM_PRESENTATION_STATE_VERSION: u64 = 4;
#[allow(dead_code)]
pub const TELEGRAM_PRESENTATION_STATE_LIMIT: usize = 4_096;
#[allow(dead_code)]
pub const TELEGRAM_PUBLICATION_CLAIM_LIMIT: usize = 4_096;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupReceiptState {
    Pending,
    Failed,
    Completed,
}

impl CleanupReceiptState {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            CleanupReceiptState::Pending => "pending",
            CleanupReceiptState::Failed => "failed",
            CleanupReceiptState::Completed => "completed",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(CleanupReceiptState::Pending),
            "failed" => Some(CleanupReceiptState::Failed),
            "completed" => Some(CleanupReceiptState::Completed),
            _ => None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCleanupReceipt {
    pub subscription_id: String,
    pub session_id: String,
    pub state: CleanupReceiptState,
    pub reason: Option<String>,
}

/// 원본 `TelegramPresentationState` + `#loadPresentationState` + `#prunePublicationReceipts`.
/// 삽입 순서를 보존하며 `completed` 정리 영수증만 `limit` 이내로 제한한다(`pending`·`failed`는 유지).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TelegramPresentationReceipts {
    limit: usize,
    claim_limit: usize,
    next_order: u64,
    pub delivered: BTreeMap<String, f64>,
    pub claimed: BTreeMap<String, f64>,
    pub ambiguous: BTreeMap<String, f64>,
    pub rejected: BTreeMap<String, f64>,
    cleanup: BTreeMap<String, (u64, TelegramCleanupReceipt)>,
}

#[allow(dead_code)]
impl Default for TelegramPresentationReceipts {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl TelegramPresentationReceipts {
    pub fn new() -> Self {
        Self::with_limits(TELEGRAM_PRESENTATION_STATE_LIMIT, TELEGRAM_PUBLICATION_CLAIM_LIMIT)
    }

    pub fn with_limits(limit: usize, claim_limit: usize) -> Self {
        Self {
            limit,
            claim_limit,
            next_order: 0,
            delivered: BTreeMap::new(),
            claimed: BTreeMap::new(),
            ambiguous: BTreeMap::new(),
            rejected: BTreeMap::new(),
            cleanup: BTreeMap::new(),
        }
    }

    pub fn cleanup_receipt_count(&self) -> usize {
        self.cleanup.len()
    }

    pub fn completed_cleanup_count(&self) -> usize {
        self.cleanup.values().filter(|(_, r)| r.state == CleanupReceiptState::Completed).count()
    }

    pub fn get_cleanup_receipt(&self, subscription_id: &str) -> Option<&TelegramCleanupReceipt> {
        self.cleanup.get(subscription_id).map(|(_, r)| r)
    }

    /// 원본 `this.#cleanupReceipts.set(id, receipt); this.#prunePublicationReceipts()`.
    /// 기존 키 갱신은 JS `Map.set`과 같이 원래 삽입 순서를 유지한다.
    pub fn upsert_cleanup_receipt(&mut self, receipt: TelegramCleanupReceipt) -> usize {
        let key = receipt.subscription_id.clone();
        if let Some(entry) = self.cleanup.get_mut(&key) {
            entry.1 = receipt;
        } else {
            let order = self.next_order;
            self.next_order = self.next_order.saturating_add(1);
            self.cleanup.insert(key, (order, receipt));
        }
        self.prune()
    }

    /// 원본 `#prunePublicationReceipts`(`telegram-daemon.ts:6018-6040`).
    /// 제거된 완료 정리 영수증 개수를 돌려준다.
    pub fn prune(&mut self) -> usize {
        let mut completed: Vec<(u64, String)> = self
            .cleanup
            .iter()
            .filter_map(|(id, (order, r))| (r.state == CleanupReceiptState::Completed).then_some((*order, id.clone())))
            .collect();
        let mut removed_cleanup = 0usize;
        if completed.len() > self.limit {
            completed.sort_unstable_by_key(|(order, _)| *order);
            let excess = completed.len() - self.limit;
            for (_, id) in completed.into_iter().take(excess) {
                if self.cleanup.remove(&id).is_some() {
                    removed_cleanup += 1;
                }
            }
        }
        Self::prune_timestamp_map(&mut self.delivered, self.limit);
        Self::prune_timestamp_map(&mut self.rejected, self.limit);
        removed_cleanup
    }

    fn prune_timestamp_map(map: &mut BTreeMap<String, f64>, limit: usize) {
        if map.len() <= limit {
            return;
        }
        let mut ordered: Vec<(f64, String)> = map.iter().map(|(k, v)| (*v, k.clone())).collect();
        ordered.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let excess = ordered.len().saturating_sub(limit);
        for (_, k) in ordered.into_iter().take(excess) {
            map.remove(&k);
        }
    }

    /// 원본 `#loadPresentationState`(`telegram-daemon.ts:5942-6015`).
    /// 반환값의 `bool`은 로드시 정리 영수증이 가지치기되어 재저장이 필요한지 여부다.
    pub fn load_from_value(raw: &Value) -> Option<(Self, bool)> {
        Self::load_from_value_with_limits(raw, TELEGRAM_PRESENTATION_STATE_LIMIT, TELEGRAM_PUBLICATION_CLAIM_LIMIT)
    }

    pub fn load_from_value_with_limits(raw: &Value, limit: usize, claim_limit: usize) -> Option<(Self, bool)> {
        let obj = raw.as_object()?;
        let version = obj.get("version").and_then(Value::as_u64)?;
        if version != 3 && version != TELEGRAM_PRESENTATION_STATE_VERSION {
            return None;
        }
        let delivered = obj.get("delivered").and_then(Value::as_object)?;
        let claimed = obj.get("claimed").and_then(Value::as_object);
        let ambiguous = obj.get("ambiguous").and_then(Value::as_object);
        let rejected = obj.get("rejected").and_then(Value::as_object);
        let cleanup = obj.get("cleanupReceipts").and_then(Value::as_object);
        let claimed_len = claimed.map_or(0, Map::len) + ambiguous.map_or(0, Map::len);
        if delivered.len() > limit.saturating_mul(2)
            || claimed_len > claim_limit
            || rejected.map_or(0, Map::len) > limit.saturating_mul(2)
        {
            return None;
        }
        let mut state = Self::with_limits(limit, claim_limit);
        for (k, v) in delivered {
            if !k.is_empty() && let Some(ts) = v.as_f64().filter(|n| n.is_finite()) {
                state.delivered.insert(k.clone(), ts);
            }
        }
        if let Some(m) = claimed {
            for (k, v) in m {
                if !k.is_empty() && let Some(ts) = v.as_f64().filter(|n| n.is_finite()) {
                    state.claimed.insert(k.clone(), ts);
                }
            }
        }
        if let Some(m) = ambiguous {
            for (k, v) in m {
                if !k.is_empty() && let Some(ts) = v.as_f64().filter(|n| n.is_finite()) {
                    state.ambiguous.insert(k.clone(), ts);
                }
            }
        }
        if let Some(m) = rejected {
            for (k, v) in m {
                if !k.is_empty() && let Some(ts) = v.as_f64().filter(|n| n.is_finite()) {
                    state.rejected.insert(k.clone(), ts);
                }
            }
        }
        if let Some(m) = cleanup {
            for (sub_id, val) in m {
                let Some(rec) = val.as_object() else { continue };
                if sub_id.is_empty() {
                    continue;
                }
                let session_ok = match rec.get("sessionId") {
                    None => true,
                    Some(v) => v.is_string(),
                };
                let Some(receipt_state) = rec.get("state").and_then(Value::as_str).and_then(CleanupReceiptState::parse) else {
                    continue;
                };
                if !session_ok {
                    continue;
                }
                let session_id = rec.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_string();
                let reason = rec.get("reason").and_then(Value::as_str).map(|s| s.chars().take(256).collect());
                let order = state.next_order;
                state.next_order = state.next_order.saturating_add(1);
                state.cleanup.insert(sub_id.clone(), (order, TelegramCleanupReceipt {
                    subscription_id: sub_id.clone(),
                    session_id,
                    state: receipt_state,
                    reason,
                }));
            }
        }
        for k in state.delivered.keys() {
            state.claimed.remove(k);
            state.ambiguous.remove(k);
            state.rejected.remove(k);
        }
        for k in state.rejected.keys() {
            state.claimed.remove(k);
            state.ambiguous.remove(k);
        }
        let loaded_cleanup = state.cleanup.len();
        state.prune();
        let cleanup_pruned = state.cleanup.len() < loaded_cleanup;
        Some((state, cleanup_pruned))
    }

    pub fn to_value(&self) -> Value {
        let mut cleanup_ordered: Vec<&(u64, TelegramCleanupReceipt)> = self.cleanup.values().collect();
        cleanup_ordered.sort_unstable_by_key(|(order, _)| *order);
        let mut cleanup_map = Map::new();
        for (_, r) in cleanup_ordered {
            let mut rec = Map::new();
            rec.insert("subscriptionId".into(), json!(r.subscription_id));
            rec.insert("sessionId".into(), json!(r.session_id));
            rec.insert("state".into(), json!(r.state.as_str()));
            if let Some(reason) = &r.reason {
                rec.insert("reason".into(), json!(reason));
            }
            cleanup_map.insert(r.subscription_id.clone(), Value::Object(rec));
        }
        json!({
            "version": TELEGRAM_PRESENTATION_STATE_VERSION,
            "delivered": self.delivered,
            "claimed": self.claimed,
            "ambiguous": self.ambiguous,
            "rejected": self.rejected,
            "cleanupReceipts": cleanup_map,
        })
    }
}

// --- 토픽 레지스트리 원자 쓰기·복구 CAS 재검증·그레이스 재개·갭 리플레이(원본 `topic-registry.ts`·`telegram-daemon.ts`) ---

const MAX_SAFE_INTEGER_U64: u64 = (1u64 << 53) - 1;

fn sync_parent_dir(dir: &Path) -> io::Result<()> {
    match fs::File::open(dir) {
        Ok(handle) => match handle.sync_all() {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP | libc::EPERM)) => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP | libc::EPERM)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// 원본 `writeTopicRegistryAtomic`(`telegram-daemon.ts:849-930`, `6ab966cc8c`):
/// 대상이 없으면 부모 디렉터리를 먼저 만들고(`ensure_dir`) `O_EXCL`(`0o600`)로 생성한 뒤 fsync·검증한다.
/// 대상이 있으면 임시 파일에 스테이징→fsync→원자적 rename→부모 디렉터리 fsync→검증한다.
#[allow(dead_code)]
pub fn write_topic_registry_atomic(file: &Path, data: &Value, expected_destination_exists: bool) -> Result<(), String> {
    let parent = file.parent().ok_or_else(|| "topic registry path has no parent directory".to_string())?;
    let serialized = serde_json::to_string_pretty(data)
        .map(|s| format!("{s}\n"))
        .map_err(|e| format!("topic registry serialization failed: {e}"))?;
    let destination_exists = match fs::read_to_string(file) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("topic registry read failed: {e}")),
    };
    if !destination_exists && expected_destination_exists {
        return Err("topic registry destination disappeared after generation validation".to_string());
    }
    if !destination_exists {
        gjc_sdk_state::durability::ensure_dir(parent)?;
        let mut handle = match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file) {
            Ok(h) => h,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err("topic registry appeared during exclusive creation".to_string());
            }
            Err(e) => return Err(format!("topic registry exclusive creation failed: {e}")),
        };
        handle
            .write_all(serialized.as_bytes())
            .and_then(|()| handle.sync_all())
            .map_err(|e| format!("topic registry exclusive write failed: {e}"))?;
        drop(handle);
        sync_parent_dir(parent).map_err(|e| format!("topic registry directory fsync failed: {e}"))?;
        let written = fs::read_to_string(file).map_err(|e| format!("topic registry verification read failed: {e}"))?;
        if written != serialized {
            return Err("exclusive topic registry creation verification failed".to_string());
        }
        return Ok(());
    }
    let tmp = parent.join(format!(
        "{}.{}.{}.{}.tmp",
        file.file_name().and_then(|n| n.to_str()).unwrap_or("topics.json"),
        std::process::id(),
        now_ms(),
        uuid::Uuid::new_v4().simple()
    ));
    let staged = (|| -> Result<(), String> {
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("topic registry staging open failed: {e}"))?;
        handle
            .write_all(serialized.as_bytes())
            .and_then(|()| handle.sync_all())
            .map_err(|e| format!("topic registry staging write failed: {e}"))?;
        drop(handle);
        fs::rename(&tmp, file).map_err(|e| format!("topic registry atomic rename failed: {e}"))?;
        sync_parent_dir(parent).map_err(|e| format!("topic registry directory fsync failed: {e}"))?;
        let written = fs::read_to_string(file).map_err(|e| format!("topic registry verification read failed: {e}"))?;
        if written != serialized {
            return Err("topic registry replacement verification failed".to_string());
        }
        Ok(())
    })();
    if staged.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    staged
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopicLifecycleState {
    Active,
    DisconnectGrace,
    ArchivePending,
    ArchiveExhausted,
    Inactive,
    LegacyQuarantined,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramTopicBinding {
    pub chat_id: String,
    pub transport: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicEndpointBinding {
    pub chat_id: String,
    pub transport: Option<String>,
    pub logical_session_id: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicEndpointAuthority {
    None,
    Unique { session_id: String },
    Ambiguous,
}

impl TopicEndpointAuthority {
    #[allow(dead_code)]
    pub fn state_name(&self) -> &'static str {
        match self {
            TopicEndpointAuthority::None => "none",
            TopicEndpointAuthority::Unique { .. } => "unique",
            TopicEndpointAuthority::Ambiguous => "ambiguous",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicCreateClaim {
    pub session_id: String,
    pub binding: Option<TopicEndpointBinding>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicRecord {
    pub topic_id: String,
    pub authority_state: Option<TopicLifecycleState>,
    pub binding_malformed: bool,
    pub archive_reason: Option<String>,
    pub chat_id: Option<String>,
    pub telegram_binding: Option<TelegramTopicBinding>,
    pub disconnect_grace_expires_at: Option<u64>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<u64>,
}

fn is_valid_binding_string(s: Option<&str>) -> bool {
    s.is_some_and(|v| !v.trim().is_empty())
}

fn has_valid_binding(binding: &TopicEndpointBinding) -> bool {
    is_valid_binding_string(Some(binding.chat_id.as_str()))
        && binding.transport.as_deref().is_none_or(|t| t == "telegram")
        && binding.logical_session_id.as_deref().is_none_or(|id| !id.trim().is_empty())
}

fn has_complete_binding(record: &TopicRecord) -> bool {
    record.telegram_binding.as_ref().is_some_and(|b| {
        is_valid_binding_string(Some(b.chat_id.as_str())) && b.transport == "telegram"
    })
}

/// 원본 `isValidTopicId`: `^[1-9]\d*$` 이고 `MAX_SAFE_INTEGER` 이하의 양수.
#[allow(dead_code)]
pub fn is_valid_topic_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else { return false };
    if !(b'1'..=b'9').contains(&first) || !bytes.all(|b| b.is_ascii_digit()) {
        return false;
    }
    value.parse::<u64>().is_ok_and(|n| n > 0 && n <= MAX_SAFE_INTEGER_U64)
}

/// 원본 `TopicRegistry`(`topic-registry.ts`) 핵심 소유권·그레이스 재개·CAS 재검증 모델.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopicRegistry {
    pub registry_generation: u64,
    pub topics: BTreeMap<String, TopicRecord>,
    pub staged: BTreeMap<String, TopicRecord>,
    pub creating_bindings: BTreeMap<String, TopicEndpointBinding>,
    pub create_claims: BTreeMap<String, TopicCreateClaim>,
}

#[allow(dead_code)]
impl TopicRegistry {
    pub fn is_active_unambiguous(&self, session_id: &str) -> bool {
        let Some(record) = self.topics.get(session_id) else { return false };
        if record.authority_state != Some(TopicLifecycleState::Active) {
            return false;
        }
        self.topics.iter().filter(|(_, r)| r.topic_id == record.topic_id).count() == 1
    }

    pub fn matches_endpoint(&self, session_id: &str, binding: &TopicEndpointBinding) -> bool {
        let Some(record) = self.topics.get(session_id) else { return false };
        self.is_active_unambiguous(session_id)
            && !record.binding_malformed
            && record.chat_id.as_deref() == Some(binding.chat_id.as_str())
    }

    /// 원본 `TopicRegistry.endpointAuthority`(`topic-registry.ts:873-900`).
    pub fn endpoint_authority(&self, binding: &TopicEndpointBinding) -> TopicEndpointAuthority {
        if !has_valid_binding(binding) {
            return TopicEndpointAuthority::Ambiguous;
        }
        let can_claim = |sid: &str, chat_id: Option<&str>| {
            chat_id.is_none_or(|c| c == binding.chat_id)
                && binding.logical_session_id.as_deref().is_none_or(|l| l == sid)
        };
        let committed: Vec<(&String, &TopicRecord)> = self
            .topics
            .iter()
            .filter(|(sid, rec)| can_claim(sid, rec.chat_id.as_deref()))
            .collect();
        let staged_count = self
            .staged
            .iter()
            .filter(|(sid, rec)| can_claim(sid, rec.chat_id.as_deref()))
            .count();
        let creating_count = self
            .creating_bindings
            .iter()
            .filter(|(sid, b)| can_claim(sid, Some(b.chat_id.as_str())))
            .count();
        let claims_count = self
            .create_claims
            .iter()
            .filter(|(sid, c)| c.binding.as_ref().is_some_and(|b| can_claim(sid, Some(b.chat_id.as_str()))))
            .count();
        if committed.is_empty() && staged_count == 0 && creating_count == 0 && claims_count == 0 {
            return TopicEndpointAuthority::None;
        }
        if committed.len() != 1 || staged_count != 0 || creating_count != 0 || claims_count != 0 {
            return TopicEndpointAuthority::Ambiguous;
        }
        let Some(&(sid, rec)) = committed.first() else {
            return TopicEndpointAuthority::Ambiguous;
        };
        if rec.chat_id.as_deref() == Some(binding.chat_id.as_str())
            && self.is_active_unambiguous(sid)
            && !rec.binding_malformed
        {
            TopicEndpointAuthority::Unique { session_id: sid.clone() }
        } else {
            TopicEndpointAuthority::Ambiguous
        }
    }

    /// 원본 `TopicRegistry.disconnectedResumeAuthority`(`topic-registry.ts:903-946`, #7870, `0dafce885e`):
    /// 활성 인바운드 권한을 넓히지 않고, 만료 전 그레이스 상태의 정확히 한 토픽만 재개 허용한다.
    pub fn disconnected_resume_authority(&self, binding: &TopicEndpointBinding, host_id: &str, now: u64) -> TopicEndpointAuthority {
        let Some(session_id) = binding.logical_session_id.as_deref() else {
            return TopicEndpointAuthority::Ambiguous;
        };
        if !has_valid_binding(binding) || !is_valid_binding_string(Some(session_id)) || !is_valid_binding_string(Some(host_id)) {
            return TopicEndpointAuthority::Ambiguous;
        }
        let Some(record) = self.topics.get(session_id) else {
            return TopicEndpointAuthority::Ambiguous;
        };
        let grace_valid = record.disconnect_grace_expires_at.is_some_and(|exp| exp > now);
        let foreign_live_lease = record.lease_owner.as_deref().is_some_and(|owner| owner != host_id)
            && record.lease_expires_at.unwrap_or(0) > now;
        if record.authority_state != Some(TopicLifecycleState::DisconnectGrace)
            || record.binding_malformed
            || record.archive_reason.is_some()
            || !is_valid_topic_id(&record.topic_id)
            || !has_complete_binding(record)
            || !grace_valid
            || record.chat_id.as_deref() != Some(binding.chat_id.as_str())
            || record.telegram_binding.as_ref().map(|b| b.chat_id.as_str()) != Some(binding.chat_id.as_str())
            || foreign_live_lease
            || self.create_claims.contains_key(session_id)
            || self.creating_bindings.contains_key(session_id)
            || self.staged.contains_key(session_id)
        {
            return TopicEndpointAuthority::Ambiguous;
        }
        let topic_conflict = self.topics.iter().any(|(id, c)| id != session_id && c.topic_id == record.topic_id)
            || self.staged.iter().any(|(id, c)| id != session_id && c.topic_id == record.topic_id);
        let claim_conflict = self
            .creating_bindings
            .iter()
            .any(|(id, c)| id != session_id && c.logical_session_id.as_deref() == Some(session_id) && c.chat_id == binding.chat_id)
            || self.create_claims.iter().any(|(id, c)| {
                id != session_id
                    && c.binding
                        .as_ref()
                        .is_some_and(|b| b.logical_session_id.as_deref() == Some(session_id) && b.chat_id == binding.chat_id)
            });
        if topic_conflict || claim_conflict {
            return TopicEndpointAuthority::Ambiguous;
        }
        TopicEndpointAuthority::Unique { session_id: session_id.to_string() }
    }

    /// 원본 `topicIsExclusive`(`telegram-daemon.ts:7459-7467`, `246a2317a6`):
    /// 확정(`topics`)·스테이징(`staged`) 레코드 중 다른 세션이 같은 `topic_id`를 점유하지 않았는지 검사한다.
    pub fn is_topic_exclusive(&self, candidate_session_id: &str) -> bool {
        let Some(record) = self.topics.get(candidate_session_id) else {
            return true;
        };
        let committed_ok = self
            .topics
            .iter()
            .all(|(id, other)| id == candidate_session_id || other.topic_id != record.topic_id);
        let staged_ok = self
            .staged
            .iter()
            .all(|(id, other)| id == candidate_session_id || other.topic_id != record.topic_id);
        committed_ok && staged_ok
    }

    /// 원본 `TopicRegistry.bindEndpoint` 핵심 승격(disconnect_grace/active -> active + chatId 바인딩).
    pub fn bind_endpoint(&mut self, session_id: &str, binding: &TopicEndpointBinding) -> bool {
        if !has_valid_binding(binding) {
            return false;
        }
        let Some(record) = self.topics.get_mut(session_id) else {
            return true;
        };
        if record.binding_malformed || record.archive_reason.is_some() {
            return false;
        }
        if record.chat_id.as_deref().is_some_and(|c| c != binding.chat_id) {
            return false;
        }
        if matches!(record.authority_state, Some(TopicLifecycleState::ArchivePending | TopicLifecycleState::ArchiveExhausted | TopicLifecycleState::LegacyQuarantined)) {
            return false;
        }
        record.authority_state = Some(TopicLifecycleState::Active);
        record.disconnect_grace_expires_at = None;
        record.chat_id = Some(binding.chat_id.clone());
        record.telegram_binding = Some(TelegramTopicBinding { chat_id: binding.chat_id.clone(), transport: "telegram".to_string() });
        true
    }

    /// 원본 `TopicRegistry.acquireLease`: 타 호스트의 미만료 임대를 침범하지 않고 임대를 갱신한다.
    pub fn acquire_lease(&mut self, session_id: &str, host_id: &str, now: u64, ttl_ms: u64) -> bool {
        let Some(record) = self.topics.get_mut(session_id) else {
            return false;
        };
        if record.lease_owner.as_deref().is_some_and(|owner| owner != host_id) && record.lease_expires_at.unwrap_or(0) > now {
            return false;
        }
        record.lease_owner = Some(host_id.to_string());
        record.lease_expires_at = Some(now.saturating_add(ttl_ms));
        true
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryCasOutcome {
    Committed,
    RejectedOwnershipConflict,
    RejectedGraceAuthority,
    RejectedBind,
    RejectedLeaseRenewal,
    ExhaustedRetries,
}

/// 원본 `#recoverTopicBinding` + `#renewTopicLease`의 2단계 CAS 재시도 루프(`246a2317a6`, `0dafce885e`):
/// CAS 경합으로 승자 상태를 채택해 재시도할 때마다 ① `is_topic_exclusive` 와 ②(그레이스 재개 시)
/// `disconnected_resume_authority`를 다시 검증하며, 임대 갱신 CAS에서도 `is_topic_exclusive`를 재검증한다.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn recover_topic_binding_cas<F>(
    registry: &mut TopicRegistry,
    candidate_session_id: &str,
    binding: &TopicEndpointBinding,
    host_id: &str,
    now: u64,
    lease_ttl_ms: u64,
    identityless_admission: Option<&str>,
    max_attempts: usize,
    mut compare_and_set: F,
) -> RecoveryCasOutcome
where
    F: FnMut(u64, &TopicRegistry) -> Result<(), TopicRegistry>,
{
    let attempts = max_attempts.max(1);
    // 1단계: endpoint bind CAS.
    let mut bind_committed = false;
    for _ in 0..attempts {
        if !registry.is_topic_exclusive(candidate_session_id) {
            return RecoveryCasOutcome::RejectedOwnershipConflict;
        }
        if identityless_admission == Some("resume")
            && registry.topics.get(candidate_session_id).and_then(|r| r.authority_state) == Some(TopicLifecycleState::DisconnectGrace)
        {
            let mut resume_binding = binding.clone();
            resume_binding.logical_session_id = Some(candidate_session_id.to_string());
            match registry.disconnected_resume_authority(&resume_binding, host_id, now) {
                TopicEndpointAuthority::Unique { session_id } if session_id == candidate_session_id => {}
                _ => return RecoveryCasOutcome::RejectedGraceAuthority,
            }
        }
        let expected_gen = registry.registry_generation;
        let mut next = registry.clone();
        if !next.bind_endpoint(candidate_session_id, binding) {
            return RecoveryCasOutcome::RejectedBind;
        }
        next.registry_generation = expected_gen.saturating_add(1);
        match compare_and_set(expected_gen, &next) {
            Ok(()) => {
                *registry = next;
                bind_committed = true;
                break;
            }
            Err(winner) => {
                *registry = winner;
            }
        }
    }
    if !bind_committed {
        return RecoveryCasOutcome::ExhaustedRetries;
    }

    // 2단계: lease renewal CAS (`#renewTopicLease(candidateSessionId, session, topicIsExclusive)`).
    if !registry.topics.contains_key(candidate_session_id) {
        return RecoveryCasOutcome::Committed;
    }
    for _ in 0..attempts {
        if !registry.is_topic_exclusive(candidate_session_id) {
            return RecoveryCasOutcome::RejectedOwnershipConflict;
        }
        let expected_gen = registry.registry_generation;
        let mut next = registry.clone();
        if !next.acquire_lease(candidate_session_id, host_id, now, lease_ttl_ms) {
            return RecoveryCasOutcome::RejectedLeaseRenewal;
        }
        next.registry_generation = expected_gen.saturating_add(1);
        match compare_and_set(expected_gen, &next) {
            Ok(()) => {
                *registry = next;
                return RecoveryCasOutcome::Committed;
            }
            Err(winner) => {
                *registry = winner;
            }
        }
    }
    RecoveryCasOutcome::ExhaustedRetries
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ReplayAdmissionContext<'a> {
    pub session_id: &'a str,
    pub endpoint_binding: &'a TopicEndpointBinding,
    pub owns_live_open_endpoint: bool,
    pub preserved_initiator_topic: bool,
    pub competing_live_claim: bool,
    pub competing_recovery_claim: bool,
    pub closed_endpoint: bool,
    pub host_id: &'a str,
    pub now: u64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayAdmissionOutcome {
    Admitted {
        candidate_session_id: String,
        generation: u64,
        last_seq: u64,
        has_gap: bool,
        replay_identity_session_id: Option<String>,
        identityless_admission: Option<&'static str>,
        telegram_topics_enabled: bool,
    },
    InvalidReplay,
    RejectedNoAdmissibleIdentity {
        endpoint_authority_state: &'static str,
    },
}

fn safe_non_neg_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64).filter(|n| *n <= MAX_SAFE_INTEGER_U64)
}

/// 원본 `TelegramNotificationDaemon` 리플레이 승인 판정(`telegram-daemon.ts:10402-10510`, #7727 + #7870):
/// - 보존 갭(`gap.kind == "sequence_gap"`, `1 <= fromSeq <= toSeq <= lastSeq`)을 허용하되,
///   비정상 갭·`generation_reset`·`gap: null`은 거절한다.
/// - 갭이 있고 리플레이 안에 `identity_header`가 없으면 정확한 소유자 재개(`can_resume_transport`)나
///   미결속 부트스트랩(`can_bootstrap_transport`)만 허용한다.
/// - `identity_header`가 없는 경우 만료 전 `disconnect_grace` 토픽을 `disconnected_resume_authority`로 재개한다.
#[allow(dead_code)]
pub fn evaluate_telegram_replay_admission(
    msg: &Value,
    topics: &TopicRegistry,
    ctx: &ReplayAdmissionContext<'_>,
) -> ReplayAdmissionOutcome {
    let Some(obj) = msg.as_object() else {
        return ReplayAdmissionOutcome::InvalidReplay;
    };
    let ok = obj.get("ok").and_then(Value::as_bool) == Some(true);
    let generation = safe_non_neg_u64(obj.get("generation")).filter(|g| *g >= 1);
    let last_seq = safe_non_neg_u64(obj.get("lastSeq"));
    let events = obj.get("events").and_then(Value::as_array);
    let has_gap = obj.contains_key("gap");
    let gap_valid = if !has_gap {
        true
    } else {
        match (obj.get("gap").and_then(Value::as_object), last_seq) {
            (Some(gap), Some(last)) => {
                let kind_ok = gap.get("kind").and_then(Value::as_str) == Some("sequence_gap");
                let from_seq = safe_non_neg_u64(gap.get("fromSeq")).filter(|n| *n >= 1);
                let to_seq = safe_non_neg_u64(gap.get("toSeq"));
                matches!((kind_ok, from_seq, to_seq), (true, Some(f), Some(t)) if f <= t && t <= last)
            }
            _ => false,
        }
    };
    let (Some(generation), Some(last_seq), Some(events)) = (generation, last_seq, events) else {
        return ReplayAdmissionOutcome::InvalidReplay;
    };
    if !ok || !gap_valid || !events.iter().all(Value::is_object) {
        return ReplayAdmissionOutcome::InvalidReplay;
    }

    let replayed: Vec<&Map<String, Value>> = events
        .iter()
        .filter_map(|event| {
            let rec = event.as_object()?;
            match rec.get("payload").and_then(Value::as_object) {
                Some(payload) => Some(payload),
                None => Some(rec),
            }
        })
        .collect();

    let mut distinct_identities = BTreeSet::new();
    let mut latest_identity: Option<&Map<String, Value>> = None;
    for frame in &replayed {
        if frame.get("type").and_then(Value::as_str) == Some("identity_header") {
            match frame.get("sessionId").and_then(Value::as_str) {
                Some(sid) if !sid.trim().is_empty() => {
                    distinct_identities.insert(sid);
                    latest_identity = Some(*frame);
                }
                _ => return ReplayAdmissionOutcome::InvalidReplay,
            }
        }
    }
    if distinct_identities.len() > 1 {
        return ReplayAdmissionOutcome::InvalidReplay;
    }

    let telegram_topics_enabled = latest_identity
        .and_then(|f| f.get("telegramTopicsEnabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let replay_identity_session_id = latest_identity
        .and_then(|f| f.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let endpoint_authority = topics.endpoint_authority(ctx.endpoint_binding);
    let disconnected_authority = if replay_identity_session_id.is_none() {
        if ctx.closed_endpoint || ctx.competing_live_claim || ctx.competing_recovery_claim {
            Some(TopicEndpointAuthority::Ambiguous)
        } else {
            Some(topics.disconnected_resume_authority(ctx.endpoint_binding, ctx.host_id, ctx.now))
        }
    } else {
        None
    };

    let active_resume = matches!(&endpoint_authority, TopicEndpointAuthority::Unique { session_id } if session_id == ctx.session_id)
        && topics.matches_endpoint(ctx.session_id, ctx.endpoint_binding);
    let grace_resume = matches!(&disconnected_authority, Some(TopicEndpointAuthority::Unique { session_id }) if session_id == ctx.session_id);
    let can_resume_transport = ctx.owns_live_open_endpoint && (active_resume || grace_resume);

    let existing = topics.topics.get(ctx.session_id);
    let inactive_successor = existing.is_some_and(|r| {
        r.authority_state == Some(TopicLifecycleState::Inactive)
            && r.chat_id.as_deref() == Some(ctx.endpoint_binding.chat_id.as_str())
    });
    let can_bootstrap_transport = (matches!(endpoint_authority, TopicEndpointAuthority::None) || inactive_successor)
        && ctx.owns_live_open_endpoint
        && (existing.is_none() || inactive_successor)
        && !ctx.preserved_initiator_topic;

    if has_gap && latest_identity.is_none() && !can_resume_transport && !can_bootstrap_transport {
        return ReplayAdmissionOutcome::InvalidReplay;
    }

    let (candidate_session_id, identityless_admission) = if let Some(sid) = replay_identity_session_id.clone() {
        (sid, None)
    } else if can_resume_transport {
        (ctx.session_id.to_string(), Some("resume"))
    } else if can_bootstrap_transport {
        (ctx.session_id.to_string(), Some("bootstrap"))
    } else {
        return ReplayAdmissionOutcome::RejectedNoAdmissibleIdentity {
            endpoint_authority_state: endpoint_authority.state_name(),
        };
    };

    ReplayAdmissionOutcome::Admitted {
        candidate_session_id,
        generation,
        last_seq,
        has_gap,
        replay_identity_session_id,
        identityless_admission,
        telegram_topics_enabled,
    }
}

// --- 단일 비행 종결 해제 병합(원본 `sdk/bus/index.ts` `terminalReleases`, `bc20419a`) ---

/// 원본 `terminalReleases`(`WeakMap<SessionRuntime, Promise<boolean>>`, `bc20419a`):
/// 시작과 종료가 경합할 때 같은 런타임의 동시 종결 호출은 진행 중인 단일 해제에 합류하고,
/// 해제가 끝난 뒤에는 항목을 지워 실패 후 명시적 재시도는 새 해제를 실행할 수 있게 한다.
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct JoinedTerminalReleaseGate {
    inner: Arc<Mutex<JoinedReleaseState>>,
}

#[derive(Debug, Default)]
struct JoinedReleaseState {
    next_token: u64,
    in_flight: BTreeMap<u64, (u64, tokio::sync::watch::Receiver<Option<bool>>)>,
}

struct JoinedReleaseCleanup {
    inner: Arc<Mutex<JoinedReleaseState>>,
    runtime_id: u64,
    token: u64,
}

impl Drop for JoinedReleaseCleanup {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight.get(&self.runtime_id).is_some_and(|(t, _)| *t == self.token) {
            guard.in_flight.remove(&self.runtime_id);
        }
    }
}

#[allow(dead_code)]
impl JoinedTerminalReleaseGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn join_or_run<F, Fut>(&self, runtime_id: u64, release: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let existing = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((_, rx)) = guard.in_flight.get(&runtime_id) {
                Err(rx.clone())
            } else {
                let token = guard.next_token;
                guard.next_token = guard.next_token.saturating_add(1);
                let (tx, rx) = tokio::sync::watch::channel(None);
                guard.in_flight.insert(runtime_id, (token, rx));
                Ok((token, tx))
            }
        };
        match existing {
            Err(mut rx) => loop {
                if let Some(outcome) = *rx.borrow() {
                    return outcome;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            },
            Ok((token, tx)) => {
                let _cleanup = JoinedReleaseCleanup { inner: Arc::clone(&self.inner), runtime_id, token };
                let outcome = release().await;
                let _ = tx.send(Some(outcome));
                outcome
            }
        }
    }
}

// --- 브로커 잠금 거절 진단(원본 `sdk/broker/lock-refusal.ts`, `66e0ee3111` / `96d5ccc0dd`) ---

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerLockRefusalRecord {
    pub refusal_code: Option<gjc_broker::lock_refusal::BrokerLockRefusalCode>,
    pub spawn_attempt_nonce: Option<String>,
    pub owner_pid: Option<i64>,
    pub recorded_at: Option<u64>,
}

/// `<agentDir>/sdk/broker.startup-exit.json`에서 `startup-lock-refused` 종료 기록을 읽는다(`66e0ee3111`).
#[allow(dead_code)]
pub fn read_broker_startup_lock_refusal(agent_dir: &Path) -> Option<BrokerLockRefusalRecord> {
    let path = agent_dir.join("sdk").join("broker.startup-exit.json");
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    if obj.get("reason").and_then(Value::as_str) != Some(gjc_broker::lock_refusal::STARTUP_LOCK_REFUSED_REASON) {
        return None;
    }
    let refusal_code = obj
        .get("refusalCode")
        .or_else(|| obj.get("lockRefusalCode"))
        .and_then(Value::as_str)
        .and_then(gjc_broker::lock_refusal::BrokerLockRefusalCode::parse);
    let spawn_attempt_nonce = obj.get("spawnAttemptNonce").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let owner_pid = obj.get("ownerPid").and_then(Value::as_i64).filter(|p| *p > 0);
    let recorded_at = obj.get("recordedAt").and_then(Value::as_u64);
    Some(BrokerLockRefusalRecord { refusal_code, spawn_attempt_nonce, owner_pid, recorded_at })
}

/// 경로 비노출 API·운영자 브로커 잠금 거절 문구(`66e0ee3111` / `96d5ccc0dd`).
#[allow(dead_code)]
pub fn format_broker_lock_refusal_operator_error(
    code: Option<gjc_broker::lock_refusal::BrokerLockRefusalCode>,
    cleanup_unverified: bool,
) -> String {
    gjc_broker::lock_refusal::broker_lock_refusal_api_message_with_cleanup(code, cleanup_unverified)
}

#[allow(dead_code)]
pub fn format_daemon_broker_lock_refusal_detail(
    err: &gjc_broker::lock_refusal::BrokerLockRefusedError,
    cleanup_unverified: bool,
) -> String {
    format_broker_lock_refusal_operator_error(Some(err.code), cleanup_unverified)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: &str) -> NotificationConfig {
        let v: Value = serde_yaml_ng::from_str(yaml).unwrap();
        notification_config(&v).unwrap()
    }

    #[test]
    fn unconfigured_status_matches_original_shape() {
        let c = cfg("startup:\n  checkUpdate: false\n");
        let out = format_status_report(&c);
        let expect = "Notifications\n  enabled: false\n  any provider effective: no\n  any provider complete: no\n  redact: false\n  verbosity: lean\n  telegram.configured: no\n  telegram.needsRepair: no\n  telegram.desired: off (legacy)\n  telegram.effective: no\n  telegram.botToken: (unset)\n  telegram.destination: (unset)\n  telegram.fingerprint: (unset)\n  discord.configured: no\n  discord.needsRepair: no\n  discord.desired: off (legacy)\n  discord.effective: no\n  discord.botToken: (unset)\n  discord.destination: (unset)\n  slack.configured: no\n  slack.needsRepair: no\n  slack.desired: off (legacy)\n  slack.effective: no\n  slack.botToken: (unset)\n  slack.destination: (unset)";
        assert_eq!(out, expect);
    }

    #[test]
    fn configured_status_shows_masked_token_and_fingerprint() {
        let token = "123456789:AAFakeTokenFakeTokenFakeTokenFakeT0ken";
        let c = cfg(&format!("notifications:\n  enabled: true\n  telegram:\n    botToken: {token}\n    chatId: \"42424242\"\n"));
        let out = format_status_report(&c);
        assert!(out.contains("  enabled: true"), "{out}");
        assert!(out.contains("  telegram.configured: yes"), "{out}");
        assert!(out.contains("  telegram.desired: on (legacy)"), "{out}");
        assert!(out.contains("  telegram.effective: yes"), "{out}");
        assert!(out.contains(&format!("  telegram.botToken: {}…(len {})", &token[..4], token.len())), "{out}");
        assert!(out.contains("  telegram.destination: 42424242"), "{out}");
        assert!(out.contains(&format!("  telegram.fingerprint: {}", token_fingerprint(token))), "{out}");
        assert!(!out.contains(token), "토큰 원문이 새면 안 된다");
    }

    #[test]
    fn mask_and_fingerprint_rules() {
        assert_eq!(mask_token(None), "(unset)");
        assert_eq!(mask_token(Some("")), "(unset)");
        assert_eq!(mask_token(Some("abcd")), "…(len 4)");
        assert_eq!(mask_token(Some("abcdef")), "abcd…(len 6)");
        let mut h = Sha256::new();
        h.update(b"tok");
        let expect = format!("{:x}", h.finalize());
        assert_eq!(token_fingerprint("tok"), &expect[..12]);
    }

    #[test]
    fn service_args_matrix() {
        match parse_notify_service_args("telegram --probe", false) {
            NotifyServiceArgs::Args { provider, probe, .. } => {
                assert_eq!(provider, Some("telegram"));
                assert!(probe);
            }
            _ => panic!(),
        }
        match parse_notify_service_args("--probe x", true) {
            NotifyServiceArgs::Error(e) => assert_eq!(e, "--probe is valid only for /notify health."),
            _ => panic!(),
        }
        match parse_notify_service_args("--provider bogus", true) {
            NotifyServiceArgs::Error(e) => assert_eq!(e, "--provider must be telegram, discord, or slack."),
            _ => panic!(),
        }
        match parse_notify_service_args("telegram extra", false) {
            NotifyServiceArgs::Error(e) => assert_eq!(e, "Health accepts only a provider and --probe."),
            _ => panic!(),
        }
        match parse_notify_service_args("--bogus", false) {
            NotifyServiceArgs::Error(e) => assert_eq!(e, "Unknown notification option: --bogus"),
            _ => panic!(),
        }
        match parse_notify_service_args("telegram --provider discord", true) {
            NotifyServiceArgs::Error(e) => assert_eq!(e, "Conflicting notification providers were supplied."),
            _ => panic!(),
        }
        match parse_notify_service_args("hello world", true) {
            NotifyServiceArgs::Args { message, .. } => assert_eq!(message.as_deref(), Some("hello world")),
            _ => panic!(),
        }
    }

    #[test]
    fn subcommand_split_lowercases_verb() {
        assert_eq!(parse_subcommand("ON rest here"), ("on".to_string(), "rest here".to_string()));
        assert_eq!(parse_subcommand(""), (String::new(), String::new()));
        assert_eq!(parse_subcommand("  Health  "), ("health".to_string(), String::new()));
    }

    #[test]
    fn unconfigured_health_report() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let state_root = dir.path().join("work").join(".gjc").join("state");
        // 자기 세션 끝점 하나(살아 있는 pid).
        let edir = endpoint_dir(&state_root);
        std::fs::create_dir_all(&edir).unwrap();
        let me = std::process::id() as i64;
        std::fs::write(edir.join("sess.json"), json!({"version":1,"sessionId":"sess","url":"ws://x","token":"t","pid":me}).to_string()).unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        let out = health_report(&c, &state_root, &agent, None, false, &http, DEFAULT_API_BASE);
        let expect = "Notification health: WARN\n  [warn] config: notifications are disabled (notifications.enabled=false)\n  [ok] daemon: no daemon ownership record (none running)\n  [ok] endpoints: 1 live, 0 unverified endpoint file(s)";
        assert_eq!(out, expect);
    }

    #[test]
    fn health_probe_requires_selection() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        let out = health_report(&c, dir.path(), &dir.path().join("a"), None, true, &http, DEFAULT_API_BASE);
        assert!(out.contains("[error] reachability: provider selection required"), "{out}");
        assert!(out.starts_with("Notification health: ERROR"), "{out}");
    }

    #[test]
    fn health_telegram_probe_unavailable_when_incomplete() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        let out = health_report(&c, dir.path(), &dir.path().join("a"), Some("telegram"), true, &http, DEFAULT_API_BASE);
        assert!(out.contains("[warn] config: telegram is not fully configured"), "{out}");
        assert!(out.contains("[error] reachability: telegram is unavailable"), "{out}");
    }

    #[test]
    fn test_unselected_failure() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        let out = send_test(&c, None, None, dir.path(), &http, DEFAULT_API_BASE);
        assert_eq!(out, "Notification test (unselected): FAILED — No notification provider is effective. Configure and enable one provider first.");
    }

    #[test]
    fn test_provider_unavailable_without_master() {
        let token = "123456789:AAFakeTokenFakeTokenFakeTokenFakeT0ken";
        let c = cfg(&format!("notifications:\n  telegram:\n    botToken: {token}\n    chatId: \"1\"\n"));
        let dir = tempfile::tempdir().unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        // 마스터(enabled)가 꺼져 있어 effective가 아니다.
        let out = send_test(&c, Some("telegram"), None, dir.path(), &http, DEFAULT_API_BASE);
        assert_eq!(out, "Notification test (telegram): FAILED — telegram is unavailable because configuration, desired intent, or the global master is off.");
        // 마스터만 켜도 데몬이 없어 runtime이 준비되지 않는다.
        let c2 = cfg(&format!("notifications:\n  enabled: true\n  telegram:\n    botToken: {token}\n    chatId: \"1\"\n"));
        let out2 = send_test(&c2, Some("telegram"), None, dir.path(), &http, DEFAULT_API_BASE);
        assert_eq!(out2, "Notification test (telegram): FAILED — telegram runtime is not ready or attached.");
    }

    #[test]
    fn recovery_no_daemon_keeps_live_endpoint() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let state_root = dir.path().join("work").join(".gjc").join("state");
        let edir = endpoint_dir(&state_root);
        std::fs::create_dir_all(&edir).unwrap();
        let me = std::process::id() as i64;
        std::fs::write(edir.join("sess.json"), json!({"sessionId":"sess","url":"ws://x","token":"t","pid":me}).to_string()).unwrap();
        let out = recovery_report(&c, &state_root, &agent);
        let expect = "Notification recovery\n  endpoints: scanned 1, removed 0, kept 1, unreadable 0, detached 0, retained successors 0, retained placeholders 0, retained unknown 0\n  debris: removed 0, kept 0, failed 0, scan failed\n  daemon: none — no daemon ownership record";
        assert_eq!(out, expect);
    }

    #[test]
    fn recovery_removes_dead_and_keeps_unknown() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let state_root = dir.path().join("work").join(".gjc").join("state");
        let edir = endpoint_dir(&state_root);
        std::fs::create_dir_all(&edir).unwrap();
        std::fs::write(edir.join("dead-ep.json"), json!({"sessionId":"dead-ep","pid":1999999998,"url":"ws://x","token":"t"}).to_string()).unwrap();
        std::fs::write(edir.join("pidless.json"), json!({"sessionId":"pidless","url":"ws://x","token":"t"}).to_string()).unwrap();
        std::fs::write(edir.join("bad.json"), b"{oops").unwrap();
        let out = recovery_report(&c, &state_root, &agent);
        assert!(out.contains("scanned 3, removed 1, kept 1, unreadable 1"), "{out}");
        assert!(out.contains("    - removed dead-ep (pid 1999999998, dead-pid)"), "{out}");
        assert!(!edir.join("dead-ep.json").exists());
        assert!(edir.join("pidless.json").exists());
    }

    #[test]
    fn recovery_clears_dead_owner_lock() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let ddir = agent.join("notifications");
        std::fs::create_dir_all(&ddir).unwrap();
        // 죽은 소유자 + 잠금.
        std::fs::write(
            ddir.join("telegram-daemon.state.json"),
            json!({"pid":1999999998,"incarnation":"linux:1","ownerId":"dead","acquisitionId":"a","tokenFingerprint":"f","chatId":"c","startedAt":1,"heartbeatAt":1,"version":1,"generation":DAEMON_GENERATION}).to_string(),
        )
        .unwrap();
        std::fs::write(ddir.join("telegram-daemon.lock"), "{}").unwrap();
        let state_root = dir.path().join("work").join(".gjc").join("state");
        let out = recovery_report(&c, &state_root, &agent);
        assert!(out.contains("daemon: cleared-dead-owner-lock — cleared lock of dead owner pid 1999999998"), "{out}");
        assert!(!ddir.join("telegram-daemon.lock").exists(), "죽은 소유자의 잠금은 지워진다");
    }

    #[test]
    fn recovery_live_owner_untouched() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let ddir = agent.join("notifications");
        std::fs::create_dir_all(&ddir).unwrap();
        let me = std::process::id() as i64;
        std::fs::write(
            ddir.join("telegram-daemon.state.json"),
            json!({"pid":me,"incarnation":"linux:1","ownerId":"live","acquisitionId":"a","tokenFingerprint":"f","chatId":"c","startedAt":1,"heartbeatAt":1,"version":1}).to_string(),
        )
        .unwrap();
        std::fs::write(ddir.join("telegram-daemon.lock"), "{}").unwrap();
        let out = recovery_report(&c, &dir.path().join("work").join(".gjc").join("state"), &agent);
        assert!(out.contains("daemon: left-active — live daemon owned by pid"), "{out}");
        assert!(ddir.join("telegram-daemon.lock").exists());
    }

    #[test]
    fn health_dead_owner_warns_about_stale_lock() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let ddir = agent.join("notifications");
        std::fs::create_dir_all(&ddir).unwrap();
        std::fs::write(
            ddir.join("telegram-daemon.state.json"),
            json!({"pid":1999999998,"incarnation":"linux:1","ownerId":"dead","acquisitionId":"a","tokenFingerprint":"f","chatId":"c","startedAt":1,"heartbeatAt":1,"version":1,"generation":DAEMON_GENERATION}).to_string(),
        )
        .unwrap();
        std::fs::write(ddir.join("telegram-daemon.lock"), "{}").unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        let out = health_report(&c, &dir.path().join("s"), &agent, None, false, &http, DEFAULT_API_BASE);
        assert!(out.contains("[warn] daemon: daemon owner pid 1999999998 is not alive; run recovery to clear the stale lock (stop cause: unknown)"), "{out}");
    }

    #[test]
    fn sanitize_redacts_token_and_fingerprint() {
        let token = "123456789:AAFakeTokenFakeTokenFakeTokenFakeT0ken";
        let c = cfg(&format!("notifications:\n  telegram:\n    botToken: {token}\n    chatId: \"1\"\n"));
        let fp = token_fingerprint(token);
        let out = sanitize_provider_diagnostic(&format!("failed {token} / {fp}"), &c, None);
        assert!(!out.contains(token) && !out.contains(&fp), "{out}");
        assert_eq!(out, "failed <redacted> / <redacted>");
        // 토큰 형태만 있어도 가린다.
        let out2 = sanitize_diagnostic("url bot999999:ABCDEFGHIJKLMNOPQRSTuvwx tail", None);
        // 원본 정규식은 `\d{6,}:`만 묶어 앞의 "bot"은 남는다.
        assert_eq!(out2, "url bot<redacted> tail");
        // 비ASCII·기호가 섞여도 전진하고 끝난다(무한 반복 회귀).
        for s in [
            "한글과 1234567:ABCDEFGHIJKLMNOPQRSTuvwx 토큰",
            "🙂🙂: not-a-token 12345:short",
            "no digits at all — ünïcödé",
            "999999:0123456789abcdefghijklmn end",
        ] {
            let out = sanitize_diagnostic(s, None);
            assert!(out.len() <= s.len() + "<redacted>".len(), "{out}");
        }
        // 숫자만 있고 토큰 형태가 아니면 그대로다.
        assert_eq!(sanitize_diagnostic("1234567890 123456", None), "1234567890 123456");
    }

    #[test]
    fn endpoint_classification_variants() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let me = std::process::id() as i64;
        std::fs::write(d.join("live.json"), json!({"sessionId":"live","url":"ws://x","token":"t","pid":me}).to_string()).unwrap();
        match classify_endpoint_file(&d.join("live.json")) {
            EndpointClassification::Endpoint { liveness, .. } => assert_eq!(liveness, "live"),
            _ => panic!(),
        }
        std::fs::write(d.join("stale.json"), json!({"sessionId":"stale","stale":true,"url":"ws://x","token":"t"}).to_string()).unwrap();
        match classify_endpoint_file(&d.join("stale.json")) {
            EndpointClassification::Endpoint { liveness, .. } => assert_eq!(liveness, "dead"),
            _ => panic!(),
        }
        std::fs::write(d.join("bad.json"), b"xx").unwrap();
        assert!(matches!(classify_endpoint_file(&d.join("bad.json")), EndpointClassification::Unreadable));
        std::fs::write(d.join("broker.json"), json!({"url":"ws://x","token":"t"}).to_string()).unwrap();
        assert!(matches!(classify_endpoint_file(&d.join("broker.json")), EndpointClassification::NonEndpoint));
        std::fs::write(d.join("plain.json"), json!({"url":"ws://x","token":"t"}).to_string()).unwrap();
        match classify_endpoint_file(&d.join("plain.json")) {
            EndpointClassification::Endpoint { liveness, session_id, .. } => {
                assert_eq!(liveness, "unknown");
                assert_eq!(session_id, "plain");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn provider_resolution_explicit_and_quarantine() {
        // 잘못된 타입은 wrong_type 이슈 → quarantined → effective 아님(원본도 desired는 명시 true다).
        let c = cfg("notifications:\n  enabled: true\n  telegram:\n    enabled: true\n    botToken: 5\n    chatId: \"1\"\n");
        let r = resolve_provider(&c, "telegram");
        assert!(r.quarantined, "{r:?}");
        assert!(!r.configured);
        assert!(r.desired_enabled, "원본: enabled 경로 이슈가 없으면 명시 enabled가 desired를 이긴다");
        assert_eq!(r.desired_source, "explicit");
        assert!(!r.effective_enabled);
        // 명시 off + 완비 → desired off, effective 아님.
        let c2 = cfg("notifications:\n  enabled: true\n  telegram:\n    enabled: false\n    botToken: \"123456789:toktoktoktoktoktoktok1\"\n    chatId: \"1\"\n");
        let r2 = resolve_provider(&c2, "telegram");
        assert!(r2.configured);
        assert!(!r2.desired_enabled);
        assert_eq!(r2.desired_source, "explicit");
        assert!(!r2.effective_enabled);
    }

    #[test]
    fn recovery_leaves_quarantine_markers_counted_by_sweep() {
        let c = cfg("x: 1\n");
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let ddir = agent.join("notifications");
        std::fs::create_dir_all(&ddir).unwrap();
        std::fs::write(
            ddir.join("telegram-daemon.state.json"),
            json!({"pid":1999999998,"incarnation":"linux:1","ownerId":"d","acquisitionId":"a","tokenFingerprint":"f","chatId":"c","startedAt":1,"heartbeatAt":1,"version":1,"generation":222}).to_string(),
        )
        .unwrap();
        std::fs::write(ddir.join("telegram-daemon.lock"), "{}").unwrap();
        let state_root = dir.path().join("work").join(".gjc").join("state");
        let edir = endpoint_dir(&state_root);
        std::fs::create_dir_all(&edir).unwrap();
        std::fs::write(edir.join("dead-ep.json"), json!({"sessionId":"dead-ep","pid":1999999998,"url":"ws://x","token":"t"}).to_string()).unwrap();
        std::fs::write(edir.join("stale-ep.json"), json!({"sessionId":"stale-ep","stale":true,"url":"ws://x","token":"t"}).to_string()).unwrap();
        let out = recovery_report(&c, &state_root, &agent);
        assert!(out.contains("debris: removed 0, kept 3, failed 0"), "{out}");
        let count = |d: &Path| std::fs::read_dir(d).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with(".gjc-delete-notification-endpoint-"))).count();
        assert_eq!(count(&edir), 2);
        assert_eq!(count(&ddir), 1);
    }

    #[test]
    fn daemon_generations_match_upstream_dev() {
        assert_eq!(DAEMON_GENERATION, 237);
        assert_eq!(SERVING_EPOCH, 88);
        assert_eq!(chat_daemon_generation("discord"), Some(93));
        assert_eq!(chat_daemon_generation("slack"), Some(100));
        assert_eq!(chat_daemon_generation("telegram"), None);
        assert_eq!(CHAT_DAEMON_GENERATIONS, [("discord", 93), ("slack", 100)]);
    }

    #[test]
    fn health_warns_on_older_generation_and_reports_unhandled_rejection_stop_cause() {
        let token = "123456789:AAFakeTokenFakeTokenFakeTokenFakeT0ken";
        let c = cfg(&format!("notifications:\n  enabled: true\n  telegram:\n    botToken: {token}\n    chatId: \"1\"\n"));
        let fp = token_fingerprint(token);
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let ddir = agent.join("notifications");
        std::fs::create_dir_all(&ddir).unwrap();
        let now = now_ms();
        let me = std::process::id() as i64;
        let inc = observe_incarnation_present(me).unwrap();
        // Live owner running old generation 222 warns against 237.
        let old_state = json!({
            "pid": me, "incarnation": inc, "ownerId": "own", "acquisitionId": "acq",
            "ownershipPhase": "ready", "tokenFingerprint": fp, "chatId": "1",
            "startedAt": now, "heartbeatAt": now, "version": 1, "generation": 222, "servingEpoch": SERVING_EPOCH
        });
        std::fs::write(ddir.join("telegram-daemon.state.json"), old_state.to_string()).unwrap();
        std::fs::write(ddir.join("telegram-daemon.lock"), json!({"pid": me, "incarnation": inc, "ownerId": "own", "acquisitionId": "acq", "startedAt": now}).to_string()).unwrap();
        let http = gjc_session::model_manager::ReqwestHttp;
        let out = health_report(&c, &dir.path().join("s"), &agent, Some("telegram"), false, &http, DEFAULT_API_BASE);
        assert!(out.contains("serves generation 222 but this build attaches only to generation 237"), "{out}");

        // Dead owner with stopCause = "unhandled_rejection" reports unhandled_rejection, not unknown (#7890).
        let dead_state = json!({
            "pid": 1999999998, "incarnation": "linux:1", "ownerId": "dead", "acquisitionId": "a",
            "tokenFingerprint": fp, "chatId": "1", "startedAt": 1, "heartbeatAt": 1,
            "version": 1, "generation": DAEMON_GENERATION, "stopCause": "unhandled_rejection"
        });
        std::fs::write(ddir.join("telegram-daemon.state.json"), dead_state.to_string()).unwrap();
        let out2 = health_report(&c, &dir.path().join("s"), &agent, Some("telegram"), false, &http, DEFAULT_API_BASE);
        assert!(out2.contains("(stop cause: unhandled_rejection)"), "{out2}");
    }

    #[test]
    fn mark_daemon_owner_stopped_persists_unhandled_rejection_and_removes_owner_marker() {
        let dir = tempfile::tempdir().unwrap();
        let paths = daemon_paths(dir.path());
        std::fs::create_dir_all(paths.dir.join("owners")).unwrap();
        let inc = "linux:12345".to_string();
        let state = json!({
            "pid": 4242, "incarnation": inc, "ownerId": "own-1", "acquisitionId": "own-1",
            "ownershipPhase": "ready", "tokenFingerprint": "fp", "chatId": "99",
            "startedAt": 100, "heartbeatAt": 200, "version": 1, "generation": DAEMON_GENERATION, "servingEpoch": SERVING_EPOCH
        });
        let lock = json!({"pid": 4242, "incarnation": inc, "ownerId": "own-1", "acquisitionId": "own-1", "startedAt": 100});
        std::fs::write(&paths.state, state.to_string()).unwrap();
        std::fs::write(&paths.lock, lock.to_string()).unwrap();
        let marker = paths.dir.join("owners").join("own-1.json");
        std::fs::write(&marker, "{}").unwrap();

        // Wrong incarnation refuses to mark stopped.
        assert!(!mark_daemon_owner_stopped(&paths, "own-1", None, Some(4242), Some(DAEMON_GENERATION), Some("unhandled_rejection"), Some(500), |_| Some("linux:99999".into())));
        assert!(marker.exists());

        // Matching owner/lock/incarnation records unhandled_rejection and clears marker.
        assert!(mark_daemon_owner_stopped(&paths, "own-1", None, Some(4242), Some(DAEMON_GENERATION), Some("unhandled_rejection"), Some(500), |_| Some("linux:12345".into())));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&paths.state).unwrap()).unwrap();
        assert_eq!(saved["stopCause"], "unhandled_rejection");
        assert_eq!(saved["stoppedAt"], 500);
        assert!(!marker.exists());

        // Resolve precedence: existing > candidate > postmortem.
        assert_eq!(resolve_daemon_stop_cause(Some("signal"), Some("unhandled_rejection")), "signal");
        assert_eq!(resolve_daemon_stop_cause(None, Some("unhandled_rejection")), "unhandled_rejection");
        assert_eq!(resolve_daemon_stop_cause(Some("bogus"), Some("bogus")), "postmortem");
    }

    #[test]
    fn redact_crash_secrets_scrubs_credential_urls_and_tokens() {
        let msg = "API request failed: https://user:password@api.example.com/resource Authorization: Bearer abcdef1234567890";
        let scrubbed = redact_crash_secrets(msg);
        assert!(!scrubbed.contains("user:password"), "{scrubbed}");
        assert!(!scrubbed.contains("abcdef1234567890"), "{scrubbed}");
        assert!(scrubbed.contains("https://«redacted-url-credential»@api.example.com/resource"), "{scrubbed}");
        assert!(scrubbed.contains("«redacted-auth»"), "{scrubbed}");
    }

    #[test]
    fn format_lifecycle_outcome_handles_live_session_and_all_reasons() {
        let live = json!({"type": "session_lifecycle_error", "reason": "live_session", "message": "Session is currently held by interactive (pid 1234)."});
        assert_eq!(format_lifecycle_outcome(&live, Some("session_resume")), "⏳ Session is currently held by interactive (pid 1234).");

        let reattach = json!({"type": "session_resume_response", "sessionId": "s1", "mode": "reattached"});
        assert_eq!(format_lifecycle_outcome(&reattach, None), "✅ Reattached to live session s1.");

        let ambig = json!({"type": "session_lifecycle_error", "reason": "ambiguous_target", "message": "", "candidates": [{"sessionId": "a", "path": "/repo"}, {"sessionId": "b"}]});
        let out = format_lifecycle_outcome(&ambig, None);
        assert!(out.contains("• a (/repo)") && out.contains("• b"), "{out}");

        let in_prog = json!({"type": "session_lifecycle_error", "reason": "terminal_uncertain", "message": "Request already IN PROGRESS"});
        assert_eq!(format_lifecycle_outcome(&in_prog, Some("session_close")), "⏳ That request is already in progress — hold on.");

        assert_eq!(stable_session_ready_publication_id(None, "s1", 7), "session-ready:s1:7");
        assert_eq!(stable_session_ready_publication_id(Some("pub-1"), "s1", 7), "pub-1");
        assert_eq!(stable_notification_publication_id(None, "s1", 7, Some(42)), Some("s1:7:42".to_string()));
        assert_eq!(stable_notification_publication_id(None, "s1", 7, None), None);
    }

    #[test]
    fn cleanup_receipts_bound_completed_only_preserving_pending_and_failed() {
        let mut receipts = TelegramPresentationReceipts::with_limits(3, 10);
        receipts.upsert_cleanup_receipt(TelegramCleanupReceipt { subscription_id: "p1".into(), session_id: "s1".into(), state: CleanupReceiptState::Pending, reason: None });
        receipts.upsert_cleanup_receipt(TelegramCleanupReceipt { subscription_id: "f1".into(), session_id: "s2".into(), state: CleanupReceiptState::Failed, reason: Some("io".into()) });
        for i in 1..=5 {
            receipts.upsert_cleanup_receipt(TelegramCleanupReceipt { subscription_id: format!("c{i}"), session_id: format!("sc{i}"), state: CleanupReceiptState::Completed, reason: None });
        }
        assert_eq!(receipts.completed_cleanup_count(), 3);
        assert!(receipts.get_cleanup_receipt("p1").is_some(), "pending must be kept");
        assert!(receipts.get_cleanup_receipt("f1").is_some(), "failed must be kept");
        assert!(receipts.get_cleanup_receipt("c1").is_none(), "oldest completed evicted");
        assert!(receipts.get_cleanup_receipt("c2").is_none(), "second oldest completed evicted");
        assert!(receipts.get_cleanup_receipt("c3").is_some());
        assert!(receipts.get_cleanup_receipt("c5").is_some());

        // Reloading oversized completed cleanup receipts prunes them and sets cleanup_pruned = true.
        let mut raw_cleanup = Map::new();
        raw_cleanup.insert("keep-pending".into(), json!({"sessionId": "sp", "state": "pending"}));
        for i in 1..=5 {
            raw_cleanup.insert(format!("done-{i}"), json!({"sessionId": format!("s{i}"), "state": "completed"}));
        }
        let raw = json!({"version": 4, "delivered": {}, "cleanupReceipts": raw_cleanup});
        let (loaded, pruned) = TelegramPresentationReceipts::load_from_value_with_limits(&raw, 2, 10).unwrap();
        assert!(pruned);
        assert_eq!(loaded.completed_cleanup_count(), 2);
        assert!(loaded.get_cleanup_receipt("keep-pending").is_some());
    }

    #[test]
    fn write_topic_registry_atomic_creates_parent_dir_and_replaces_existing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested").join("notifications").join("telegram-topics.json");
        // Missing destination with expected_destination_exists=true fails closed.
        assert!(write_topic_registry_atomic(&file, &json!({"version": 2, "topics": {}}), true).is_err());
        // Missing destination creates parent directory and writes atomically (6ab966cc8c).
        write_topic_registry_atomic(&file, &json!({"version": 2, "topics": {"s1": {"topicId": "10"}}}), false).unwrap();
        assert!(file.exists());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        // Existing destination replaces cleanly without leaving tmp debris.
        write_topic_registry_atomic(&file, &json!({"version": 2, "topics": {"s1": {"topicId": "20"}}}), true).unwrap();
        let reloaded: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(reloaded["topics"]["s1"]["topicId"], "20");
        let tmps: Vec<_> = std::fs::read_dir(file.parent().unwrap()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(tmps.is_empty(), "no staging tmp debris left behind: {tmps:?}");
    }

    fn grace_record(topic_id: &str, chat_id: &str, expires_at: u64) -> TopicRecord {
        TopicRecord {
            topic_id: topic_id.to_string(),
            authority_state: Some(TopicLifecycleState::DisconnectGrace),
            binding_malformed: false,
            archive_reason: None,
            chat_id: Some(chat_id.to_string()),
            telegram_binding: Some(TelegramTopicBinding { chat_id: chat_id.to_string(), transport: "telegram".to_string() }),
            disconnect_grace_expires_at: Some(expires_at),
            lease_owner: Some("host-a".to_string()),
            lease_expires_at: Some(expires_at),
        }
    }

    #[test]
    fn disconnected_resume_authority_and_cas_retry_ownership_recheck() {
        let mut reg = TopicRegistry::default();
        reg.topics.insert("s1".into(), grace_record("101", "chat-1", 5_000));
        let binding = TopicEndpointBinding { chat_id: "chat-1".into(), transport: Some("telegram".into()), logical_session_id: Some("s1".into()) };

        // Active endpointAuthority stays Ambiguous (does not widen active inbound authority).
        assert_eq!(reg.endpoint_authority(&binding), TopicEndpointAuthority::Ambiguous);
        // Unexpired grace admits unique resume for host-a.
        assert_eq!(reg.disconnected_resume_authority(&binding, "host-a", 4_000), TopicEndpointAuthority::Unique { session_id: "s1".into() });
        // Expired grace fails closed.
        assert_eq!(reg.disconnected_resume_authority(&binding, "host-a", 5_000), TopicEndpointAuthority::Ambiguous);
        // Foreign live lease fails closed.
        assert_eq!(reg.disconnected_resume_authority(&binding, "host-b", 4_000), TopicEndpointAuthority::Ambiguous);

        // CAS retry where winner steals topic_id 101 for s2 rejects during bind retry (246a2317a6).
        let mut reg_bind_race = reg.clone();
        let mut bind_attempts = 0usize;
        let outcome = recover_topic_binding_cas(&mut reg_bind_race, "s1", &binding, "host-a", 4_000, 60_000, Some("resume"), 3, |expected_gen, _| {
            bind_attempts += 1;
            let mut winner = reg.clone();
            winner.registry_generation = expected_gen + 1;
            winner.topics.insert("s2".into(), TopicRecord {
                authority_state: Some(TopicLifecycleState::Active),
                ..grace_record("101", "chat-1", 9_000)
            });
            Err(winner)
        });
        assert_eq!(outcome, RecoveryCasOutcome::RejectedOwnershipConflict);
        assert_eq!(bind_attempts, 1);

        // CAS retry where bind succeeds, then winner steals topic_id during lease renewal rejects (246a2317a6).
        let mut reg_lease_race = reg.clone();
        let mut calls = 0usize;
        let outcome2 = recover_topic_binding_cas(&mut reg_lease_race, "s1", &binding, "host-a", 4_000, 60_000, Some("resume"), 3, |expected_gen, next| {
            calls += 1;
            if calls == 1 {
                Ok(())
            } else {
                let mut winner = next.clone();
                winner.registry_generation = expected_gen + 1;
                winner.topics.insert("s2".into(), TopicRecord {
                    authority_state: Some(TopicLifecycleState::Active),
                    ..grace_record("101", "chat-1", 9_000)
                });
                Err(winner)
            }
        });
        assert_eq!(outcome2, RecoveryCasOutcome::RejectedOwnershipConflict);
        assert_eq!(calls, 2);

        // Benign CAS retry without topic collision commits both bind and lease.
        let mut reg_ok = reg.clone();
        let mut ok_calls = 0usize;
        let outcome3 = recover_topic_binding_cas(&mut reg_ok, "s1", &binding, "host-a", 4_000, 60_000, Some("resume"), 4, |expected_gen, _| {
            ok_calls += 1;
            if ok_calls == 1 {
                let mut winner = reg.clone();
                winner.registry_generation = expected_gen + 1;
                Err(winner)
            } else {
                Ok(())
            }
        });
        assert_eq!(outcome3, RecoveryCasOutcome::Committed);
        assert_eq!(reg_ok.topics.get("s1").unwrap().authority_state, Some(TopicLifecycleState::Active));
        assert_eq!(reg_ok.topics.get("s1").unwrap().lease_expires_at, Some(64_000));
    }

    #[test]
    fn replay_admission_accepts_valid_retention_gaps_and_grace_resume() {
        let mut reg = TopicRegistry::default();
        reg.topics.insert("s1".into(), grace_record("101", "chat-1", 5_000));
        let binding = TopicEndpointBinding { chat_id: "chat-1".into(), transport: Some("telegram".into()), logical_session_id: Some("s1".into()) };
        let ctx = ReplayAdmissionContext {
            session_id: "s1",
            endpoint_binding: &binding,
            owns_live_open_endpoint: true,
            preserved_initiator_topic: false,
            competing_live_claim: false,
            competing_recovery_claim: false,
            closed_endpoint: false,
            host_id: "host-a",
            now: 4_000,
        };

        // Valid retention gap + identity-less grace resume succeeds (#7727 + #7870).
        let gapped_grace = json!({
            "ok": true, "generation": 2, "lastSeq": 15,
            "gap": {"kind": "sequence_gap", "fromSeq": 1, "toSeq": 10},
            "events": [{"seq": 11, "payload": {"type": "assistant_delta", "text": "hi"}}]
        });
        assert_eq!(
            evaluate_telegram_replay_admission(&gapped_grace, &reg, &ctx),
            ReplayAdmissionOutcome::Admitted {
                candidate_session_id: "s1".into(),
                generation: 2,
                last_seq: 15,
                has_gap: true,
                replay_identity_session_id: None,
                identityless_admission: Some("resume"),
                telegram_topics_enabled: false,
            }
        );

        // Valid retention gap with identity_header succeeds even when grace is expired.
        let expired_ctx = ReplayAdmissionContext { now: 6_000, ..ctx.clone() };
        let gapped_with_id = json!({
            "ok": true, "generation": 2, "lastSeq": 15,
            "gap": {"kind": "sequence_gap", "fromSeq": 1, "toSeq": 10},
            "events": [{"seq": 12, "payload": {"type": "identity_header", "sessionId": "s1", "telegramTopicsEnabled": true}}]
        });
        assert_eq!(
            evaluate_telegram_replay_admission(&gapped_with_id, &reg, &expired_ctx),
            ReplayAdmissionOutcome::Admitted {
                candidate_session_id: "s1".into(),
                generation: 2,
                last_seq: 15,
                has_gap: true,
                replay_identity_session_id: Some("s1".into()),
                identityless_admission: None,
                telegram_topics_enabled: true,
            }
        );

        // Identity-less gapped replay after grace expiry fails closed as InvalidReplay.
        assert_eq!(evaluate_telegram_replay_admission(&gapped_grace, &reg, &expired_ctx), ReplayAdmissionOutcome::InvalidReplay);

        // Malformed gaps (generation_reset, null, out-of-range) fail closed as InvalidReplay.
        for bad_gap in [
            json!(null),
            json!({"kind": "generation_reset", "fromSeq": 1, "toSeq": 5}),
            json!({"kind": "sequence_gap", "fromSeq": 0, "toSeq": 5}),
            json!({"kind": "sequence_gap", "fromSeq": 6, "toSeq": 5}),
            json!({"kind": "sequence_gap", "fromSeq": 1, "toSeq": 16}),
        ] {
            let bad = json!({"ok": true, "generation": 2, "lastSeq": 15, "gap": bad_gap, "events": []});
            assert_eq!(evaluate_telegram_replay_admission(&bad, &reg, &ctx), ReplayAdmissionOutcome::InvalidReplay);
        }
    }

    #[test]
    fn joined_terminal_release_deduplicates_concurrent_stops_and_allows_retry_after_failure() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let gate = Arc::new(JoinedTerminalReleaseGate::new());
            let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let barrier = Arc::new(tokio::sync::Notify::new());

            let mut handles = Vec::new();
            for _ in 0..3 {
                let g = Arc::clone(&gate);
                let r = Arc::clone(&runs);
                let b = Arc::clone(&barrier);
                handles.push(tokio::spawn(async move {
                    g.join_or_run(77, || async move {
                        r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        b.notified().await;
                        false
                    })
                    .await
                }));
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            barrier.notify_one();
            for h in handles {
                assert!(!h.await.unwrap());
            }
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1, "3 concurrent stops must join 1 release");

            // After settlement, explicit retry runs a fresh release.
            let retry_ok = gate
                .join_or_run(77, || async {
                    runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    true
                })
                .await;
            assert!(retry_ok);
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn broker_lock_refusal_reader_and_path_free_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let sdk_dir = dir.path().join("sdk");
        std::fs::create_dir_all(&sdk_dir).unwrap();
        std::fs::write(
            sdk_dir.join("broker.startup-exit.json"),
            json!({
                "reason": "startup-lock-refused",
                "refusalCode": "host_unqualified",
                "spawnAttemptNonce": "nonce-123",
                "ownerPid": 8888,
                "recordedAt": 1700000000000u64
            })
            .to_string(),
        )
        .unwrap();
        let rec = read_broker_startup_lock_refusal(dir.path()).unwrap();
        assert_eq!(rec.refusal_code, Some(gjc_broker::lock_refusal::BrokerLockRefusalCode::HostUnqualified));
        assert_eq!(rec.spawn_attempt_nonce.as_deref(), Some("nonce-123"));
        assert_eq!(rec.owner_pid, Some(8888));

        let msg = format_broker_lock_refusal_operator_error(rec.refusal_code, true);
        assert_eq!(
            msg,
            "SDK broker startup refused existing lock, held by an owner whose liveness cannot be verified. Spawned broker cleanup was not verified."
        );
        let live_err = gjc_broker::lock_refusal::BrokerLockRefusedError {
            message: "raw /secret/path/broker.lock".into(),
            lock_path: "/secret/path/broker.lock".into(),
            code: gjc_broker::lock_refusal::BrokerLockRefusalCode::LiveOwner,
            owner_pid: 42,
        };
        let detail = format_daemon_broker_lock_refusal_detail(&live_err, false);
        assert!(!detail.contains("/secret/path"), "{detail}");
        assert_eq!(detail, "SDK broker startup refused existing lock, held by a live owner.");
    }

    #[test]
    fn process_incarnation_and_utf8_subcommand_edges() {
        assert!(is_process_incarnation(Some("linux:12345")));
        assert!(is_process_incarnation(Some("darwin:1700000000:123456")));
        assert!(is_process_incarnation(Some("windows:133500000000000000")));
        assert!(!is_process_incarnation(Some("darwin:0:123")));
        assert!(!is_process_incarnation(Some("windows:0123")));
        assert!(!is_process_incarnation(None));
        // Multibyte whitespace (ideographic space U+3000) must not panic.
        assert_eq!(parse_subcommand("HEALTH\u{3000}telegram"), ("health".to_string(), "telegram".to_string()));
    }
}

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

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// 원본 `telegram-daemon-contract.ts`의 `DAEMON_GENERATION`.
pub const DAEMON_GENERATION: u64 = 222;
/// 원본 `telegram-daemon-contract.ts`의 `SERVING_EPOCH`.
pub const SERVING_EPOCH: u64 = 88;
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
    Path::new(&format!("/proc/{pid}")).exists()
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
        Some(v) if v.is_object() => Ok(v.as_object().unwrap().clone()),
        Some(_) => Err(CONFIGURATION_ERROR.to_string()),
    }
}

fn provider_object(value: Option<&Value>, path: &str, issues: &mut Vec<Issue>) -> Map<String, Value> {
    match value {
        None | Some(Value::Null) => Map::new(),
        Some(v) if v.is_object() => v.as_object().unwrap().clone(),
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
    if !value.is_object() {
        add_issue(issues, path, "invalid_container");
        return None;
    }
    let raw = value.as_object().unwrap();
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
    if effective.len() == 1 { Some(effective[0]) } else { None }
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
    format!("{:x}", h.finalize())[..12].to_string()
}

/// 원본 `TELEGRAM_TOKEN_PATTERN`: `<6자 이상 숫자>:<20자 이상 base64url류>`를 가린다.
fn redact_token_shapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        // 후보 시작: 숫자 연속 6자 이상 + ':'
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let digits = i - start;
        if digits >= 6 && i < bytes.len() && bytes[i] == b':' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-') {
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
            out.push_str(&text[start..i]);
        } else {
            let ch_len = text[start..].chars().next().map(char::len_utf8).unwrap_or(1);
            out.push_str(&text[start..start + ch_len]);
            i = start + ch_len;
        }
    }
    out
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

fn is_stop_cause(v: Option<&Value>) -> Option<String> {
    match v.and_then(Value::as_str) {
        Some(s @ ("stop" | "reload" | "signal" | "idle_timeout" | "ownership_loss" | "startup_failed" | "unexpected_exception" | "postmortem")) => Some(s.to_string()),
        _ => None,
    }
}

/// 원본 `isProcessIncarnation`(`linux:`/`darwin:`/`windows:` 형태).
pub fn is_process_incarnation(v: Option<&str>) -> bool {
    let Some(s) = v else { return false };
    if let Some(rest) = s.strip_prefix("linux:") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = s.strip_prefix("darwin:") {
        let mut it = rest.split(':');
        return it.next().is_some_and(|a| !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit()) && a != "0")
            && it.next().is_some_and(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()))
            && it.next().is_none();
    }
    false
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
    let current = gjc_sdk::broker::process_incarnation(state.pid as u32);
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
    use std::io::Write;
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
    let current = gjc_sdk::broker::process_incarnation(pid as u32);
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
    let self_incarnation = gjc_sdk::broker::process_incarnation(std::process::id());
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
    match trimmed.find(|c: char| c.is_whitespace()) {
        None => (trimmed.to_lowercase(), String::new()),
        Some(i) => (trimmed[..i].to_lowercase(), trimmed[i + 1..].trim().to_string()),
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
    while i < tokens.len() {
        let token = tokens[i];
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
                Some(&token["--provider=".len()..])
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
            json!({"pid":1999999998,"incarnation":"linux:1","ownerId":"dead","acquisitionId":"a","tokenFingerprint":"f","chatId":"c","startedAt":1,"heartbeatAt":1,"version":1,"generation":222}).to_string(),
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
            json!({"pid":1999999998,"incarnation":"linux:1","ownerId":"dead","acquisitionId":"a","tokenFingerprint":"f","chatId":"c","startedAt":1,"heartbeatAt":1,"version":1,"generation":222}).to_string(),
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
}

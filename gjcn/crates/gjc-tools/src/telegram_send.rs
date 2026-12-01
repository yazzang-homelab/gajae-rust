//! `telegram_send` 도구: 작업 공간 안의 파일 한 개를 연결된 텔레그램 대화로 보낸다(원본 `tools/telegram-send.ts`).
//!
//! 도구가 하는 일은 경로 가두기(작업 공간 루트 안의 일반 파일, 50 MiB 이하)와 문구다. 실제 전달은 세션별로 등록되는
//! 전달자([`register_telegram_file_sink`], 원본 `sdk/bus/attachment-registry.ts`)가 한다. 원본에서 전달자를 등록하는 쪽은
//! 알림 런타임(`sdk/bus/index.ts` `enableNotifications`)인데 이 재구현에는 그 런타임이 없어 등록하는 코드가 없다:
//! 그래서 실행하면 늘 "not connected" 오류까지 간다. 등록하는 쪽이 생기면 도구는 고치지 않아도 된다.
//!
//! 도구 자체는 알림 설정이 텔레그램을 실제로 켰을 때만 만들어진다(원본 `createIf`). 꺼져 있으면 원본 `LazyAgentTool`은
//! 목록에 설명만 싣고 실행 때 `Tool "telegram_send" failed to load`로 실패한다.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

const DESCRIPTION: &str = include_str!("../prompts/telegram_send.md");
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_FILE_MIB: u64 = MAX_FILE_BYTES / (1024 * 1024);

/// 전달자가 받는 파일(원본 `TelegramFileSink`의 인자).
#[derive(Debug, Clone)]
pub struct TelegramFile {
    pub path: PathBuf,
    pub caption: Option<String>,
    pub mime: String,
}

/// 전달 결과: 성공이거나 오류 문구.
pub type TelegramFileSink = Arc<dyn Fn(TelegramFile) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

fn sinks() -> &'static Mutex<HashMap<String, TelegramFileSink>> {
    static SINKS: OnceLock<Mutex<HashMap<String, TelegramFileSink>>> = OnceLock::new();
    SINKS.get_or_init(Mutex::default)
}

/// 등록을 거둔다: 지금도 자기 전달자일 때만 지운다.
pub struct SinkRegistration {
    session_id: String,
    sink: TelegramFileSink,
}

impl Drop for SinkRegistration {
    fn drop(&mut self) {
        let mut map = sinks().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(&self.session_id).is_some_and(|s| Arc::ptr_eq(s, &self.sink)) {
            map.remove(&self.session_id);
        }
    }
}

/// 세션 id의 전달자를 등록한다(원본 `registerTelegramFileSink`). 돌려받은 값을 버리면 등록이 풀린다.
pub fn register_telegram_file_sink(session_id: &str, sink: TelegramFileSink) -> SinkRegistration {
    sinks().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(session_id.to_string(), sink.clone());
    SinkRegistration { session_id: session_id.to_string(), sink }
}

fn sink_for(session_id: &str) -> Option<TelegramFileSink> {
    sinks().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(session_id).cloned()
}

/// 원본 `Bun.file(path).type`: 확장자로 정하는 MIME. Bun은 글자 형식에 `;charset=utf-8`을 붙인다.
pub fn mime_for(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "txt" | "log" => "text/plain;charset=utf-8",
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html;charset=utf-8",
        "css" => "text/css;charset=utf-8",
        "csv" => "text/csv;charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript;charset=utf-8",
        "json" => "application/json;charset=utf-8",
        "xml" => "text/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "wasm" => "application/wasm",
        "yaml" | "yml" => "text/yaml",
        "ts" | "tsx" => "text/javascript;charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// 원본 `isProviderEffectivelyEnabled(getNotificationConfig(settings), "telegram")`를 전역 설정 계층에서 계산한다.
/// 알림 설정 해석(`sdk/bus/config.ts` `parseNotificationSettingsSnapshot`·`providerFacts`·`resolveNotificationProvider`)의 텔레그램 몫이다:
/// 컨테이너 모양이나 값 종류가 틀린 칸이 하나라도 있으면(`missing` 외 문제) 격리되어 꺼진다. 전역 설정이 깨졌으면(원본은 예외) 꺼진 것으로 본다.
pub fn telegram_effectively_enabled(global: &Value) -> bool {
    let Some(root) = (match global {
        Value::Object(o) => Some(o),
        Value::Null => None,
        _ => return false,
    }) else {
        return false;
    };
    let notifications = match root.get("notifications") {
        None => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => return false,
    };
    let enabled = match notifications.get("enabled") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return false,
    };
    // 전역 `daemon.idleTimeoutMs`·`redact`·`verbosity`·`sessionScope`가 틀려도 원본은 예외를 던진다.
    if notifications.get("daemon").is_some_and(|d| !d.is_object()) {
        return false;
    }
    if let Some(Value::Object(d)) = notifications.get("daemon")
        && let Some(v) = d.get("idleTimeoutMs")
        && !v.as_f64().is_some_and(|n| n.is_finite() && n > 0.0)
    {
        return false;
    }
    if notifications.get("redact").is_some_and(|v| !v.is_boolean()) {
        return false;
    }
    if notifications.get("verbosity").is_some_and(|v| !matches!(v.as_str(), Some("lean" | "verbose"))) {
        return false;
    }
    if notifications.get("sessionScope").is_some_and(|v| !matches!(v.as_str(), Some("all" | "primary"))) {
        return false;
    }
    let telegram = match notifications.get("telegram") {
        None => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => return false, // invalid_container
    };
    let quarantined = std::cell::Cell::new(false);
    let string_field = |key: &str| -> Option<String> {
        match telegram.get(key) {
            None => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(_) => {
                quarantined.set(true);
                None
            }
        }
    };
    let bot_token = string_field("botToken");
    let chat_id = string_field("chatId");
    let container = |key: &str| -> Map<String, Value> {
        match telegram.get(key) {
            None => Map::new(),
            Some(Value::Object(o)) => o.clone(),
            Some(_) => {
                quarantined.set(true);
                Map::new()
            }
        }
    };
    let (btw, rich, rich_draft, tool_activity, streaming, topics) =
        (container("btw"), container("rich"), container("richDraft"), container("toolActivity"), container("streaming"), container("topics"));
    for sub in [&btw, &rich, &rich_draft, &tool_activity, &streaming] {
        if sub.get("enabled").is_some_and(|v| !v.is_boolean()) {
            quarantined.set(true);
        }
    }
    if topics.get("nameTemplate").is_some_and(|v| !v.as_str().is_some_and(|s| !s.trim().is_empty())) {
        quarantined.set(true);
    }
    if telegram.get("sound").is_some_and(|v| !matches!(v.as_str(), Some("all" | "important" | "none"))) {
        quarantined.set(true);
    }
    let explicit = match telegram.get("enabled") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        // 칸 자체가 틀리면 의도가 명시된 것으로 보고 끈다.
        Some(_) => return false,
    };
    if let Some(activation) = telegram.get("activation") {
        match activation {
            Value::Object(entries) => {
                let valid = entries.iter().all(|(identity, marker)| {
                    marker.as_object().is_some_and(|m| {
                        matches!(m.get("state").and_then(Value::as_str), Some("inactive" | "blocked"))
                            && m.get("identity").and_then(Value::as_str).is_some_and(|i| !i.is_empty() && i == identity)
                            && m.get("updatedAt").is_some_and(Value::is_string)
                            && m.get("reason").is_none_or(|r| matches!(r.as_str(), Some("saved_inactive" | "identity_mismatch")))
                    })
                });
                if !valid {
                    quarantined.set(true);
                }
            }
            _ => quarantined.set(true),
        }
    }
    let quarantined = quarantined.get();
    let configured = bot_token.is_some() && chat_id.is_some();
    let desired = explicit.unwrap_or(configured && !quarantined);
    enabled && desired && configured && !quarantined
}

/// 원본 `path.resolve(root, requested)`.
fn resolve_against(root: &Path, requested: &str) -> PathBuf {
    let joined = root.join(requested);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 원본 `resolveContainedFile`: 실제 경로로 풀어 루트 안의 일반 파일만 통과시킨다.
fn resolve_contained_file(cwd: &Path, requested: &str) -> Result<PathBuf, String> {
    let root = std::fs::canonicalize(cwd).map_err(|_| "workspace root is unavailable".to_string())?;
    let absolute = resolve_against(&root, requested);
    let real = std::fs::canonicalize(&absolute).map_err(|_| format!("file not found: {requested}"))?;
    match real.strip_prefix(&root) {
        Ok(rel) if !rel.as_os_str().is_empty() => {}
        _ => return Err("path escapes the workspace root; only files inside the project can be sent".to_string()),
    }
    let stat = std::fs::metadata(&real).map_err(|_| format!("file not found: {requested}"))?;
    if !stat.is_file() {
        return Err("not a regular file".to_string());
    }
    if stat.len() > MAX_FILE_BYTES {
        return Err(format!("file exceeds Telegram document limit ({MAX_FILE_MIB} MiB)"));
    }
    Ok(real)
}

/// `telegram_send` 도구.
pub struct TelegramSendTool {
    enabled: bool,
}

impl TelegramSendTool {
    /// `enabled`는 [`telegram_effectively_enabled`]의 값이다.
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }
}

fn details(path: &str, caption: Option<&str>, ok: bool, error: Option<&str>) -> Value {
    let mut d = Map::new();
    d.insert("path".into(), json!(path));
    if let Some(c) = caption {
        d.insert("caption".into(), json!(c));
    }
    d.insert("ok".into(), json!(ok));
    if let Some(e) = error {
        d.insert("error".into(), json!(e));
    }
    Value::Object(d)
}

impl AgentTool for TelegramSendTool {
    fn name(&self) -> &str {
        "telegram_send"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": { "type": "string" },
                "path": { "type": "string", "description": "file path (absolute or relative to cwd) to send to Telegram; must resolve inside the workspace" },
                "caption": { "description": "optional caption", "type": "string" }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            if !self.enabled {
                return Err(ToolError::new("Tool \"telegram_send\" failed to load"));
            }
            let requested = crate::req_str(&args, "path")?.to_string();
            let caption = args.get("caption").and_then(Value::as_str).map(str::to_string);
            let fail = |text: String, path: &str, error: &str| {
                ToolResult::error(text).with_details(details(path, caption.as_deref(), false, Some(error)))
            };
            let session_id = ctx.scope.as_ref().map(|s| s.session_id()).filter(|id| !id.is_empty());
            let Some(session_id) = session_id else {
                return Ok(fail("telegram_send: no active session id".into(), &requested, "no active session id"));
            };
            let abs = match resolve_contained_file(&ctx.cwd, &requested) {
                Ok(p) => p,
                Err(e) => return Ok(fail(format!("telegram_send: {e}"), &requested, &e)),
            };
            let abs_text = abs.to_string_lossy().into_owned();
            let Some(sink) = sink_for(&session_id) else {
                return Ok(fail(
                    "telegram_send: Telegram notifications are not connected for this session".into(),
                    &abs_text,
                    "Telegram notifications are not connected",
                ));
            };
            let file = TelegramFile { path: abs.clone(), caption: caption.clone(), mime: mime_for(&abs).to_string() };
            match sink(file).await {
                Ok(()) => {
                    let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    Ok(ToolResult::text(format!("Sent {name} to Telegram.")).with_details(details(&abs_text, caption.as_deref(), true, None)))
                }
                Err(e) => Ok(fail(format!("telegram_send failed: {e}"), &abs_text, &e)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 켜짐_판정은_토큰과_채팅_id와_격리를_따른다() {
        let on = json!({"notifications": {"enabled": true, "telegram": {"botToken": "1:a", "chatId": "42"}}});
        assert!(telegram_effectively_enabled(&on));
        assert!(!telegram_effectively_enabled(&json!({})));
        assert!(!telegram_effectively_enabled(&json!({"notifications": {"enabled": true, "telegram": {"botToken": "1:a"}}})));
        assert!(!telegram_effectively_enabled(&json!({"notifications": {"enabled": true, "telegram": {"botToken": "1:a", "chatId": "42", "enabled": false}}})));
        // 칸 하나라도 틀리면 격리되어 꺼진다.
        assert!(!telegram_effectively_enabled(&json!({"notifications": {"enabled": true, "telegram": {"botToken": "1:a", "chatId": "42", "sound": "loud"}}})));
    }

    #[test]
    fn 작업_공간_밖과_일반_파일이_아닌_것은_거절한다() {
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir_all(w.join("sub")).unwrap();
        std::fs::write(w.join("a.txt"), "x").unwrap();
        std::fs::write(d.path().join("out.txt"), "x").unwrap();
        assert!(resolve_contained_file(&w, "a.txt").is_ok());
        assert_eq!(resolve_contained_file(&w, "../out.txt").unwrap_err(), "path escapes the workspace root; only files inside the project can be sent");
        assert_eq!(resolve_contained_file(&w, "nope.txt").unwrap_err(), "file not found: nope.txt");
        assert_eq!(resolve_contained_file(&w, "sub").unwrap_err(), "not a regular file");
    }
}

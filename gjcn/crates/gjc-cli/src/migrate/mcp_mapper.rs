//! 출처 MCP 서버 항목을 GJC `MCPServerConfig`로 옮긴다(원본 `migrate/mcp-mapper.ts`의 `mapMcpEntry`).
//!
//! 비밀 간접 참조 필드는 값을 읽지 않고 경고만 남긴다. 모르는 필드도 값은 옮기지 않는다.

use serde_json::{Map, Value};

use super::{Source, Status};

pub enum Mapped {
    Ok(Value, Vec<String>),
    Err(Status, String),
}

fn recognized(source: Source) -> &'static [&'static str] {
    match source {
        Source::ClaudeCode | Source::Opencode => &["type", "command", "args", "env", "url", "headers", "enabled", "timeout", "cwd", "protocol"],
        Source::Codex => &[
            "type",
            "command",
            "args",
            "env",
            "url",
            "http_headers",
            "cwd",
            "enabled",
            "timeout",
            "tool_timeout_sec",
            "protocol",
            "env_vars",
            "env_http_headers",
            "bearer_token_env_var",
            "startup_timeout_sec",
            "enabled_tools",
            "disabled_tools",
        ],
    }
}

/// `undefined`면 `Ok(None)`, 문자열 배열이 아니면 `Err`.
fn string_array(v: Option<&Value>) -> Result<Option<Vec<Value>>, ()> {
    match v {
        None => Ok(None),
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => Ok(Some(a.clone())),
        Some(_) => Err(()),
    }
}

fn string_record(v: Option<&Value>) -> Result<Option<Map<String, Value>>, ()> {
    match v {
        None => Ok(None),
        Some(Value::Object(m)) if m.values().all(Value::is_string) => Ok(Some(m.clone())),
        Some(_) => Err(()),
    }
}

fn js_number(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 { Value::from(f as i64) } else { serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null) }
}

pub fn map_entry(source: Source, name: &str, raw: &Value) -> Mapped {
    let Some(raw) = raw.as_object() else {
        return Mapped::Err(Status::FailedInvalidSource, format!("server \"{name}\" is not an object"));
    };
    let mut warnings = Vec::new();
    if source == Source::Codex {
        for field in ["env_vars", "env_http_headers", "bearer_token_env_var"] {
            if raw.contains_key(field) {
                warnings.push(format!("omitted secret-indirection field \"{field}\" for \"{name}\" (value not read)"));
            }
        }
        for field in ["startup_timeout_sec", "enabled_tools", "disabled_tools"] {
            if raw.contains_key(field) {
                warnings.push(format!("omitted unsupported field \"{field}\" for \"{name}\""));
            }
        }
    }
    for (field, _) in super::yaml::js_key_order(raw) {
        if !recognized(source).contains(&field.as_str()) {
            warnings.push(format!("omitted unknown field \"{field}\" for \"{name}\""));
        }
    }
    let raw_type = raw.get("type").and_then(Value::as_str);
    let command = raw.get("command").and_then(Value::as_str);
    let url = raw.get("url").and_then(Value::as_str);

    let mut protocol = None;
    if let Some(p) = raw.get("protocol") {
        match p.as_str() {
            Some(v @ ("auto" | "2026-07-28" | "legacy")) => protocol = Some(v),
            _ => warnings.push(format!("omitted unsupported protocol value for \"{name}\" (defaulting to safe negotiation)")),
        }
    }
    let mut base = Map::new();
    if let Some(Value::Bool(b)) = raw.get("enabled") {
        base.insert("enabled".into(), Value::Bool(*b));
    }
    if let Some(t @ Value::Number(_)) = raw.get("timeout") {
        base.insert("timeout".into(), t.clone());
    }
    if source == Source::Codex
        && let Some(sec) = raw.get("tool_timeout_sec").and_then(Value::as_f64)
    {
        base.insert("timeout".into(), js_number(sec * 1000.0));
    }

    // JS 참 거짓: 빈 문자열은 거짓이다.
    let has_command = command.is_some_and(|c| !c.is_empty());
    let has_url = url.is_some_and(|u| !u.is_empty());
    let (wants_stdio, wants_http) = if source == Source::Opencode {
        (raw_type == Some("local") || (raw_type.is_none_or(str::is_empty) && has_command), matches!(raw_type, Some("remote" | "sse")))
    } else {
        (has_command || raw_type == Some("stdio"), matches!(raw_type, Some("http" | "sse")) || (!has_command && has_url))
    };

    if wants_stdio {
        let Some(command) = command.filter(|c| !c.is_empty()) else {
            return Mapped::Err(Status::SkippedUnmappable, format!("server \"{name}\" has no command for stdio transport"));
        };
        let Ok(args) = string_array(raw.get("args")) else {
            return Mapped::Err(Status::FailedInvalidSource, format!("server \"{name}\" has invalid \"args\""));
        };
        let Ok(env) = string_record(raw.get("env")) else {
            return Mapped::Err(Status::FailedInvalidSource, format!("server \"{name}\" has invalid \"env\""));
        };
        let mut config = Map::new();
        config.insert("type".into(), "stdio".into());
        config.insert("command".into(), command.into());
        config.extend(base);
        if let Some(args) = args {
            config.insert("args".into(), Value::Array(args));
        }
        if let Some(env) = env {
            config.insert("env".into(), Value::Object(env));
        }
        if let Some(Value::String(cwd)) = raw.get("cwd") {
            config.insert("cwd".into(), Value::String(cwd.clone()));
        }
        return Mapped::Ok(Value::Object(config), warnings);
    }

    if wants_http {
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            return Mapped::Err(Status::SkippedUnmappable, format!("server \"{name}\" has no url for http/sse transport"));
        };
        let header_source = if source == Source::Codex { raw.get("http_headers") } else { raw.get("headers") };
        let Ok(headers) = string_record(header_source) else {
            return Mapped::Err(Status::FailedInvalidSource, format!("server \"{name}\" has invalid headers"));
        };
        let mut config = Map::new();
        config.insert("type".into(), if raw_type == Some("sse") { "sse" } else { "http" }.into());
        config.insert("url".into(), url.into());
        config.extend(base);
        if let Some(h) = headers {
            config.insert("headers".into(), Value::Object(h));
        }
        if let Some(p) = protocol {
            config.insert("protocol".into(), p.into());
        }
        return Mapped::Ok(Value::Object(config), warnings);
    }

    Mapped::Err(Status::SkippedUnmappable, format!("server \"{name}\" has neither a usable command nor url"))
}

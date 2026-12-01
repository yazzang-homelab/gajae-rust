//! 원본 `runtime-mcp/config-writer.ts`·`scope-config.ts`·`startup-policy.ts`·`redaction.ts`(`redactMCPEndpoint`)의 설정 파일 읽기·쓰기·검증.
//!
//! 설정은 `serde_json::Value`(키 순서 보존)로 다룬다: 원본이 `JSON.parse`→객체 펼침→`JSON.stringify(…, null, 2)`로 파일을 다시 쓰기 때문에
//! 기존 키의 순서·미지의 키가 그대로 남아야 한다. JS 객체는 정수형 키를 오름차순으로 앞에 두므로 `js_order`가 같은 순서를 만든다.
//! 오류는 원본의 `Error` 메시지(처리 안 된 예외로 출력되는 것들)를 그대로 문자열로 돌려준다.

use serde_json::{Map, Value};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

/// 원본 `MCP_CONFIG_SCHEMA_URL`.
pub const MCP_CONFIG_SCHEMA_URL: &str = "https://raw.githubusercontent.com/Yeachan-Heo/gajae-code/main/packages/coding-agent/src/config/mcp-schema.json";

/// 원본 `DEFAULT_MCP_STARTUP_WAIT_MS`·`MCP_STARTUP_WAIT_GRACE_MS`·`MAX_MCP_STARTUP_WAIT_MS`.
pub const DEFAULT_MCP_STARTUP_WAIT_MS: u32 = 250;
pub const MCP_STARTUP_WAIT_GRACE_MS: u32 = 500;
pub const MAX_MCP_STARTUP_WAIT_MS: u32 = 1750;

/// 원본 `AutoloadStatus`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AutoloadStatus {
    Autoload,
    AutoloadOff,
    Disabled,
}

impl AutoloadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AutoloadStatus::Autoload => "autoload",
            AutoloadStatus::AutoloadOff => "autoload-off",
            AutoloadStatus::Disabled => "disabled",
        }
    }
}

/// 원본 `computeAutoloadStatus`.
pub fn compute_autoload_status(name: &str, config: &Value, disabled: &[String]) -> AutoloadStatus {
    if config.get("enabled") == Some(&Value::Bool(false)) || disabled.iter().any(|d| d == name) {
        return AutoloadStatus::Disabled;
    }
    if config.get("autoload") == Some(&Value::Bool(false)) {
        return AutoloadStatus::AutoloadOff;
    }
    AutoloadStatus::Autoload
}

/// JS 객체의 키 순서: 배열 인덱스형 정수 키(오름차순)가 먼저, 나머지는 삽입 순서.
pub fn js_order(map: Map<String, Value>) -> Map<String, Value> {
    fn index_of(key: &str) -> Option<u32> {
        let canonical = key == "0" || (!key.is_empty() && !key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit()));
        if canonical { key.parse::<u32>().ok().filter(|n| *n != u32::MAX) } else { None }
    }
    if !map.keys().any(|k| index_of(k).is_some()) {
        return map;
    }
    let mut ints: Vec<(u32, String, Value)> = Vec::new();
    let mut rest: Vec<(String, Value)> = Vec::new();
    for (k, v) in map {
        match index_of(&k) {
            Some(n) => ints.push((n, k, v)),
            None => rest.push((k, v)),
        }
    }
    ints.sort_by_key(|(n, _, _)| *n);
    ints.into_iter().map(|(_, k, v)| (k, v)).chain(rest).collect()
}

/// 원본 `readMCPConfigFile`: 파일이 없으면 `{mcpServers: {}}`. 그 밖의 읽기·파싱 실패는 처리 안 된 예외 문구.
pub fn read_config(path: &Path) -> Result<Map<String, Value>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut m = Map::new();
            m.insert("mcpServers".to_string(), Value::Object(Map::new()));
            return Ok(m);
        }
        Err(e) => return Err(format!("{}: {}", io_code(&e), path.display())),
    };
    if text.trim().is_empty() {
        return Err("SyntaxError: JSON Parse error: Unexpected EOF".to_string());
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Ok(js_order(m)),
        Ok(Value::Null) => Err("TypeError: null is not an object (evaluating 'existing.mcpServers')".to_string()),
        // 객체가 아닌 JSON(배열·문자열·숫자)은 `.mcpServers`가 undefined라 빈 설정처럼 움직이고 다시 쓸 때 펼침이 만든 객체가 된다.
        Ok(_) => Ok(Map::new()),
        Err(e) => Err(format!("SyntaxError: JSON Parse error: {}", json_parse_message(&text, &e))),
    }
}

fn io_code(e: &std::io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(13) => "EACCES: permission denied, open",
        Some(21) => "EISDIR: illegal operation on a directory, read",
        _ => "Error",
    }
}

/// JavaScriptCore `JSON.parse` 오류 문구(실측한 경우: 닫는 괄호 기대·속성 이름·쉼표·작은따옴표·식별자·EOF·문자열·숫자). serde가 실패했을 때만 쓴다.
pub(crate) fn json_parse_message(text: &str, e: &serde_json::Error) -> String {
    let mut p = Jsc { b: text.as_bytes(), i: 0 };
    match p.document() {
        Err(message) => message,
        Ok(()) => e.to_string(),
    }
}

struct Jsc<'a> {
    b: &'a [u8],
    i: usize,
}

impl Jsc<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn document(&mut self) -> Result<(), String> {
        self.value()?;
        self.ws();
        if self.i < self.b.len() { Err("Unable to parse JSON string".to_string()) } else { Ok(()) }
    }
    fn value(&mut self) -> Result<(), String> {
        self.ws();
        match self.peek() {
            None => Err("Unexpected EOF".to_string()),
            Some(b'{') => {
                self.i += 1;
                self.ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(());
                }
                let mut first = true;
                loop {
                    self.ws();
                    if self.peek() == Some(b'\'') {
                        return Err("Single quotes (') are not allowed in JSON".to_string());
                    }
                    if self.peek() != Some(b'"') {
                        return Err(if first { "Expected '}'" } else { "Property name must be a string literal" }.to_string());
                    }
                    first = false;
                    self.string()?;
                    self.ws();
                    if self.peek() != Some(b':') {
                        return Err("Expected ':' before value in object property definition".to_string());
                    }
                    self.i += 1;
                    self.value()?;
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err("Expected '}'".to_string()),
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(());
                }
                loop {
                    self.value()?;
                    self.ws();
                    match self.peek() {
                        Some(b',') => {
                            self.i += 1;
                            self.ws();
                            if self.peek() == Some(b']') {
                                return Err("Unexpected comma at the end of array expression".to_string());
                            }
                        }
                        Some(b']') => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err("Expected ']'".to_string()),
                    }
                }
            }
            Some(b'"') => self.string(),
            Some(b'\'') => Err("Single quotes (') are not allowed in JSON".to_string()),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(c) if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => {
                let start = self.i;
                while self.i < self.b.len() && (self.b[self.i].is_ascii_alphanumeric() || matches!(self.b[self.i], b'_' | b'$')) {
                    self.i += 1;
                }
                let ident = String::from_utf8_lossy(&self.b[start..self.i]).into_owned();
                if matches!(ident.as_str(), "true" | "false" | "null") { Ok(()) } else { Err(format!("Unexpected identifier \"{ident}\"")) }
            }
            Some(_) => {
                let rest = String::from_utf8_lossy(&self.b[self.i..]);
                Err(format!("Unexpected token '{}'", rest.chars().next().unwrap_or(' ')))
            }
        }
    }
    fn string(&mut self) -> Result<(), String> {
        self.i += 1;
        loop {
            match self.peek() {
                None | Some(b'\n') => return Err("Unterminated string".to_string()),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b'\\') => {
                    self.i += 2;
                }
                Some(_) => self.i += 1,
            }
        }
    }
    fn number(&mut self) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(c) if c.is_ascii_digit() => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.i += 1;
                }
            }
            _ => return Err("Invalid number".to_string()),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err("Invalid number".to_string());
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err("Invalid number".to_string());
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        Ok(())
    }
}

/// 원본 `validateServerName`.
pub fn validate_server_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("Server name cannot be empty");
    }
    if name.encode_utf16().count() > 100 {
        return Some("Server name is too long (max 100 characters)");
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return Some("Server name can only contain letters, numbers, dash, underscore, and dot");
    }
    None
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(_) => true,
    }
}

/// 원본 `validateServerConfig`.
pub fn validate_server_config(name: &str, config: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(sharing) = config.get("sharing")
        && sharing.as_str() != Some("per-session")
        && sharing.as_str() != Some("shared")
    {
        errors.push(format!("Server \"{name}\": sharing must be \"per-session\" or \"shared\""));
    }
    if let Some(protocol) = config.get("protocol")
        && !matches!(protocol.as_str(), Some("auto" | "2026-07-28" | "legacy"))
    {
        errors.push(format!("Server \"{name}\": protocol must be \"auto\", \"2026-07-28\", or \"legacy\""));
    }
    let server_type = match config.get("type") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => "stdio".to_string(),
        Some(Value::String(s)) if s.is_empty() => "stdio".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let has_command = truthy(config.get("command"));
    let has_url = truthy(config.get("url"));
    if has_command && has_url {
        errors.push(format!("Server \"{name}\": both \"command\" and \"url\" are set - server should be either stdio (command) OR http/sse (url), not both"));
    }
    match server_type.as_str() {
        "stdio" => {
            if !has_command {
                errors.push(format!("Server \"{name}\": stdio server requires \"command\" field"));
            }
        }
        "http" | "sse" => {
            if !has_url {
                errors.push(format!("Server \"{name}\": {server_type} server requires \"url\" field"));
            }
        }
        other => errors.push(format!("Server \"{name}\": unknown server type \"{other}\"")),
    }
    errors
}

/// 원본 `writeMCPConfigFile`: `$schema`를 맨 앞에 두고, 부모 폴더(0700)를 만든 뒤 같은 폴더의 임시 파일(0600, 새로 만들기)에 쓰고 이름을 바꾼다.
pub fn write_config(path: &Path, config: &Map<String, Value>) -> Result<(), String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {}", io_code(&e), dir.display()))?;
    let mut out = Map::new();
    out.insert("$schema".to_string(), config.get("$schema").cloned().unwrap_or_else(|| Value::String(MCP_CONFIG_SCHEMA_URL.to_string())));
    for (k, v) in config {
        out.insert(k.clone(), v.clone());
    }
    let content = serde_json::to_string_pretty(&Value::Object(out)).map_err(|e| e.to_string())?;
    let tmp = format!("{}.{}.tmp", path.display(), uuid::Uuid::new_v4());
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(content.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {}", io_code(&e), path.display()));
    }
    Ok(())
}

fn servers_of(config: &Map<String, Value>) -> Map<String, Value> {
    match config.get("mcpServers") {
        Some(Value::Object(m)) => js_order(m.clone()),
        _ => Map::new(),
    }
}

/// 원본 `getMCPServer`.
pub fn get_server(path: &Path, name: &str) -> Result<Option<Value>, String> {
    let config = read_config(path)?;
    Ok(servers_of(&config).get(name).filter(|v| truthy(Some(v))).cloned())
}

/// 원본 `upsertMCPServer`의 결과.
#[derive(PartialEq, Eq)]
pub enum Upsert {
    Added,
    Updated,
    Skipped,
}

impl Upsert {
    pub fn as_str(&self) -> &'static str {
        match self {
            Upsert::Added => "added",
            Upsert::Updated => "updated",
            Upsert::Skipped => "skipped",
        }
    }
}

/// 원본 `upsertMCPServer`(→`addMCPServer`/`updateMCPServer`): 이름 검증 → 있으면 `force`일 때만 덮어씀 → 설정 검증 → 쓰기.
pub fn upsert_server(path: &Path, name: &str, server: Value, force: bool) -> Result<Upsert, String> {
    if let Some(e) = validate_server_name(name) {
        return Err(format!("Error: {e}"));
    }
    let existing = get_server(path, name)?.is_some();
    if existing && !force {
        return Ok(Upsert::Skipped);
    }
    let errors = validate_server_config(name, &server);
    if !errors.is_empty() {
        return Err(format!("Error: Invalid server config: {}", errors.join("; ")));
    }
    let mut config = read_config(path)?;
    let mut servers = servers_of(&config);
    servers.insert(name.to_string(), server);
    config.insert("mcpServers".to_string(), Value::Object(js_order(servers)));
    write_config(path, &config)?;
    Ok(if existing { Upsert::Updated } else { Upsert::Added })
}

/// 원본 `removeMCPServer`.
pub fn remove_server(path: &Path, name: &str) -> Result<(), String> {
    let mut config = read_config(path)?;
    let mut servers = servers_of(&config);
    if !servers.get(name).is_some_and(|v| truthy(Some(v))) {
        return Err(format!("Error: Server \"{name}\" not found in {}", path.display()));
    }
    servers.shift_remove(name);
    config.insert("mcpServers".to_string(), Value::Object(js_order(servers)));
    write_config(path, &config)
}

/// 원본 `readDisabledServers`.
pub fn read_disabled(path: &Path) -> Result<Vec<String>, String> {
    let config = read_config(path)?;
    Ok(match config.get("disabledServers") {
        Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(),
        _ => Vec::new(),
    })
}

/// 원본 `readMCPConfigFile(...).mcpServers ?? {}` (이름 순서는 호출자가 정한다).
pub fn read_servers(path: &Path) -> Result<Map<String, Value>, String> {
    Ok(servers_of(&read_config(path)?))
}

/// 원본 `redactMCPEndpoint`: 사용자·비밀번호·경로(`/` 제외)·쿼리 값을 `<redacted>`로, 해시는 지운다. 파싱 실패는 전체가 `<redacted>`.
pub fn redact_endpoint(value: &Value) -> Value {
    let s = match value {
        Value::Null => return Value::Null,
        Value::String(s) if s.is_empty() => return value.clone(),
        Value::String(s) => s.clone(),
        Value::Bool(false) => return value.clone(),
        Value::Number(n) if n.as_f64() == Some(0.0) => return value.clone(),
        _ => return Value::String("<redacted>".to_string()),
    };
    let Ok(mut url) = url::Url::parse(&s) else {
        return Value::String("<redacted>".to_string());
    };
    if !url.username().is_empty() {
        let _ = url.set_username("<redacted>");
    }
    if url.password().is_some_and(|p| !p.is_empty()) {
        let _ = url.set_password(Some("<redacted>"));
    }
    if url.path() != "/" {
        url.set_path("/<redacted>");
    }
    let mut keys: Vec<String> = Vec::new();
    for (k, _) in url.query_pairs() {
        let k = k.into_owned();
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    if !keys.is_empty() {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for k in &keys {
            ser.append_pair(k, "<redacted>");
        }
        url.set_query(Some(&ser.finish()));
    }
    url.set_fragment(None);
    Value::String(url.to_string())
}

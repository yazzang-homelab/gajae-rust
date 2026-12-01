//! 도구 허락(permission) 체계. 세션 호스트의 `permission_mode.set`·`permission.channel.set`·`permission.respond`·
//! `permission.requests.list`와, 허락이 필요한 도구 호출을 멈춰 세우는 감싸기([`GuardedTool`]).
//!
//! 원본 근거
//! - `sdk/host/external-permissions.ts`: 요청 모양·검사 문구·60초 제한·대기 64개·크기 상한·configure/list/respond/cancelPending,
//!   `installControls`(모드가 바뀌면 대기 취소, 채널을 켜면 모드를 prompt로).
//! - `session/agent-session.ts` 2179(`PERMISSION_OPTIONS`)·2302(`getPermissionIntent`)·12977(`setSdkPermissionMode`)·
//!   12997(`setSdkPermissionProvider`: 공급자가 바뀌면 늘 허락·늘 거절 기억을 비운다)·14088(`#wrapToolForAcpPermission`).
//! - `modes/runtime-init.ts` 321(`permission_mode.set`).
//!
//! 상태는 호스트 스레드(제어 처리)와 도는 도구가 같이 쓰므로 `Arc<Mutex<…>>`이고, 대기 요청의 답은 oneshot 채널로 전한다.
//! 호스트가 아닌 실행(print)은 이 상태를 달지 않으므로 도구를 감싸지 않는다(원본 기본 모드 `allow`와 같다).
//!
//! 원본과 다른 점
//! - JS 문자열의 홀 서로게이트는 다루지 않는다(Rust 문자열에 없다). 제목 자르기는 UTF-16 단위로 세되 쌍 가운데서 끊지 않는다.
//! - 모드 바뀜의 "정책 세대(epoch)" 중단은 대기 요청 취소로만 낸다(밖에서 보이는 결과는 같다).

use gjc_core::{AgentTool, Cancel, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::oneshot;

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_MAX_PENDING: usize = 64;
const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_AGGREGATE_REQUEST_BYTES: usize = 192 * 1024;
const MAX_COMMENT_LENGTH: usize = 4096;
const PERMISSION_TITLE_PREVIEW: usize = 80;

/// 허락을 묻는 도구(원본 `PERMISSION_REQUIRED_TOOLS`).
pub const PERMISSION_REQUIRED_TOOLS: &[&str] =
    &["bash", "monitor", "eval", "edit", "delete", "move", "github", "computer", "python", "recipe", "ssh", "debug", "bisect"];

/// 클라이언트에 내보이는 선택지(원본 `PERMISSION_OPTIONS`): (optionId, name, kind).
const OPTIONS: [(&str, &str, &str); 4] = [
    ("allow_once", "Allow once", "allow_once"),
    ("allow_always", "Always allow", "allow_always"),
    ("reject_once", "Reject", "reject_once"),
    ("reject_always", "Always reject", "reject_always"),
];

/// 오류 코드가 붙은 거절. 제어·조회 응답의 `error`가 된다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermError {
    pub code: &'static str,
    pub message: String,
}

fn invalid<T>(message: &str) -> Result<T, PermError> {
    Err(PermError { code: "invalid_input", message: message.into() })
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `nonEmptyBoundedString`.
fn bounded(value: Option<&Value>, max: usize) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty() && utf16_len(s) <= max)
}

fn exact_keys(map: &Map<String, Value>, required: &[&str], optional: &[&str]) -> bool {
    required.iter().all(|k| map.contains_key(*k)) && map.keys().all(|k| required.contains(&k.as_str()) || optional.contains(&k.as_str()))
}

/// 앞 `max` UTF-16 단위(쌍 가운데서는 끊지 않는다).
fn utf16_prefix(s: &str, max: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in s.chars() {
        units += c.len_utf16();
        if units > max {
            break;
        }
        out.push(c);
    }
    out
}

// ---- 표시용 글(원본 agent-session.ts 2230–2300) ----

fn is_approval_format(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// 제어 바이트는 보이는 토큰 하나로, 나머지는 차례대로 둔다. 줄바꿈은 `flatten`이면 공백 하나로 접는다.
fn visible_approval_text(value: &str, flatten_newlines: bool) -> String {
    let mut out = String::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        let code = c as u32;
        if flatten_newlines && (c == '\n' || c == '\r') {
            out.push(' ');
            while chars.peek().is_some_and(|n| *n == '\n' || *n == '\r') {
                chars.next();
            }
            continue;
        }
        if c == '\n' {
            out.push('\n');
            continue;
        }
        if code <= 0x1f {
            out.push('^');
            out.push(char::from_u32(code + 0x40).unwrap_or('?'));
            continue;
        }
        if code == 0x7f {
            out.push_str("^?");
            continue;
        }
        if (0x80..=0x9f).contains(&code) {
            out.push_str(&format!("<{code:x}>"));
            continue;
        }
        if is_approval_format(c) {
            continue;
        }
        out.push(c);
    }
    out
}

fn prompt_title(value: &str, max: Option<usize>) -> String {
    let visible = visible_approval_text(value, true);
    match max {
        Some(max) if utf16_len(&visible) > max => utf16_prefix(&visible, max),
        _ => visible,
    }
}

fn prompt_body(value: &str) -> String {
    visible_approval_text(value, false)
}

// ---- 어느 도구·인자에 허락을 묻는가(원본 getPermissionIntent) ----

/// 허락 의도: 제목, 위치로 보일 경로, 늘 허락·늘 거절을 기억하는 열쇠.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent {
    pub tool_name: String,
    pub title: String,
    pub paths: Option<Vec<String>>,
    pub cache_key: String,
}

fn is_shell_tool(name: &str) -> bool {
    matches!(name, "bash" | "monitor" | "ssh")
}

fn is_execution_tool(name: &str) -> bool {
    is_shell_tool(name) || matches!(name, "eval" | "python" | "recipe" | "debug" | "bisect")
}

/// 원본 `getStringProperty`: 글이면 빈 글도 그대로 돌려준다.
fn sprop<'a>(a: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    a.get(key).and_then(Value::as_str)
}

fn truthy(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// `edit`의 지우기·옮기기 의도(원본 `getEditDestructiveIntent`): (종류, 경로들).
fn edit_destructive(args: &Value) -> Option<(&'static str, Vec<String>)> {
    let a = args.as_object()?;
    if let Some(edits) = a.get("edits").and_then(Value::as_array) {
        let path = truthy(sprop(a, "path"));
        if let Some(path) = path {
            for edit in edits.iter().filter_map(Value::as_object) {
                if sprop(edit, "op") == Some("delete") {
                    return Some(("delete", vec![path.to_string()]));
                }
            }
        }
        for edit in edits.iter().filter_map(Value::as_object) {
            if let Some(rename) = truthy(sprop(edit, "rename"))
                && sprop(edit, "op") != Some("create")
            {
                let paths = match path {
                    Some(p) => vec![p.to_string(), rename.to_string()],
                    None => vec![rename.to_string()],
                };
                return Some(("move", paths));
            }
        }
    }
    if let Some(input) = truthy(sprop(a, "input")) {
        return apply_patch_destructive(input);
    }
    None
}

/// `apply_patch` 봉투의 지우기·옮기기 의도(원본 `getEditDestructiveIntent`의 `input` 가지): 실제 봉투 파서로 풀어 첫 지우기, 없으면 이름 바꾸기가 붙은 첫 항목을 고른다.
/// 봉투가 아니거나 비어 있으면(원본은 파서 예외를 삼킨다) 파괴 의도가 아니다.
fn apply_patch_destructive(input: &str) -> Option<(&'static str, Vec<String>)> {
    use gjc_tools::patch::envelope::{Operation, parse_apply_patch};
    let entries = parse_apply_patch(input).ok().filter(|e| !e.is_empty())?;
    if let Some(entry) = entries.iter().find(|e| e.op == Operation::Delete) {
        return Some(("delete", vec![entry.path.clone()]));
    }
    entries.iter().find_map(|e| e.rename.as_ref().map(|to| ("move", vec![e.path.clone(), to.clone()])))
}

const GITHUB_READ_ONLY_OPS: [&str; 7] = ["repo_view", "search_issues", "search_prs", "search_code", "search_commits", "search_repos", "run_watch"];
const GITHUB_SIDE_EFFECT_OPS: [&str; 3] = ["pr_create", "pr_checkout", "pr_push"];
const GITHUB_TITLE_MAX: usize = 160;

/// 원본 `tools/github-side-effect.ts` `clip`.
fn github_clip(value: &str) -> String {
    let replaced: String = value.chars().map(|c| if (c as u32) <= 0x1f || c as u32 == 0x7f { ' ' } else { c }).collect();
    let cleaned = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if utf16_len(&cleaned) <= GITHUB_TITLE_MAX {
        return cleaned;
    }
    format!("{}…", utf16_prefix(&cleaned, GITHUB_TITLE_MAX - 1))
}

fn github_string<'a>(a: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    sprop(a, key).map(str::trim).filter(|s| !s.is_empty())
}

fn github_pr(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        Some(Value::Array(items)) => {
            let parts: Vec<&str> = items.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).collect();
            if parts.is_empty() { "the current pull request".into() } else { parts.join(", ") }
        }
        _ => "the current pull request".into(),
    }
}

/// 원본 `githubPermissionIntent`: 읽기 전용 op은 묻지 않는다. 없거나 모르는 op은 묻는다.
fn github_intent(args: &Value) -> Option<(String, String)> {
    let empty = Map::new();
    let record = args.as_object().unwrap_or(&empty);
    let op = record.get("op").and_then(Value::as_str);
    if op.is_some_and(|op| GITHUB_READ_ONLY_OPS.contains(&op)) {
        return None;
    }
    let cache_op = op.filter(|op| GITHUB_SIDE_EFFECT_OPS.contains(op)).unwrap_or("unspecified");
    let title = match op.unwrap_or("") {
        "pr_push" => {
            let branch = github_string(record, "branch").unwrap_or("the current branch");
            let lease = if record.get("forceWithLease") == Some(&Value::Bool(true)) { " with --force-with-lease" } else { "" };
            github_clip(&format!("Push {branch} to its pull request branch{lease} using stored git credentials"))
        }
        "pr_checkout" => {
            let force = if record.get("force") == Some(&Value::Bool(true)) { " and reset the local branch" } else { "" };
            github_clip(&format!("Check out {} into ~/.gjc/wt, write branch git config, and may add a remote{force}", github_pr(record.get("pr"))))
        }
        "pr_create" => {
            let repo = github_string(record, "repo").unwrap_or("the current repository");
            let head = github_string(record, "head").unwrap_or("the current branch");
            let base = github_string(record, "base").unwrap_or("the default base");
            github_clip(&format!("Create a pull request on {repo} from {head} into {base} with gh"))
        }
        _ => "Run a github operation that is not read-only".into(),
    };
    Some((title, format!("github:{cache_op}")))
}

/// 원본 `getPermissionIntent`. 묻지 않는 호출이면 `None`.
pub fn permission_intent(tool_name: &str, args: &Value) -> Option<Intent> {
    let empty = Map::new();
    let a = args.as_object().unwrap_or(&empty);
    let make = |title: String, paths: Option<Vec<String>>, cache_key: &str| Intent { tool_name: tool_name.into(), title, paths, cache_key: cache_key.into() };
    let or_name = |title: String| if title.is_empty() { tool_name.to_string() } else { title };
    match tool_name {
        "bash" | "monitor" | "ssh" => {
            let title = truthy(sprop(a, "command")).map(|c| prompt_title(c, Some(PERMISSION_TITLE_PREVIEW))).unwrap_or_default();
            Some(make(or_name(title), None, tool_name))
        }
        "eval" => {
            let cell = a.get("cells").and_then(Value::as_array).and_then(|cells| cells.iter().find_map(Value::as_object));
            let title = cell.and_then(|c| truthy(sprop(c, "title"))).map(|t| prompt_title(t, None)).unwrap_or_default();
            let language = cell.and_then(|c| truthy(sprop(c, "language")));
            let title = if !title.is_empty() {
                title
            } else {
                let fallback = language.map(|l| prompt_title(&format!("Eval {l}"), None)).unwrap_or_default();
                if fallback.is_empty() { "eval".into() } else { fallback }
            };
            Some(make(title, None, tool_name))
        }
        "python" => {
            if sprop(a, "action") == Some("clear") {
                return Some(make("python clear".into(), None, tool_name));
            }
            let title = truthy(sprop(a, "code")).map(|c| prompt_title(c, Some(PERMISSION_TITLE_PREVIEW))).unwrap_or_default();
            Some(make(if title.is_empty() { "python".into() } else { title }, None, tool_name))
        }
        "recipe" | "bisect" => {
            let key = if tool_name == "recipe" { "op" } else { "run" };
            let title = truthy(sprop(a, key)).map(|c| prompt_title(c, Some(PERMISSION_TITLE_PREVIEW))).unwrap_or_default();
            Some(make(if title.is_empty() { tool_name.into() } else { title }, None, tool_name))
        }
        "delete" => {
            let path = truthy(sprop(a, "path"));
            let title = path.map(|p| prompt_title(&format!("Delete {p}"), None)).unwrap_or_default();
            Some(make(or_name(title), path.map(|p| vec![p.to_string()]), tool_name))
        }
        "move" => {
            let first = |keys: &[&str]| keys.iter().find_map(|k| sprop(a, k));
            let from = first(&["oldPath", "path", "from"]);
            let to = first(&["newPath", "to", "destination"]);
            if let (Some(from), Some(to)) = (truthy(from), truthy(to)) {
                let title = prompt_title(&format!("Move {from} to {to}"), None);
                return Some(make(or_name(title), Some(vec![from.to_string(), to.to_string()]), tool_name));
            }
            let title = truthy(from).map(|f| prompt_title(&format!("Move {f}"), None)).unwrap_or_default();
            Some(make(or_name(title), truthy(from).map(|f| vec![f.to_string()]), tool_name))
        }
        "edit" => {
            let (kind, paths) = edit_destructive(args)?;
            if kind == "delete" {
                let title = prompt_title(&format!("Delete {}", paths.first().map(String::as_str).unwrap_or("edit target")), None);
                return Some(make(if title.is_empty() { "edit".into() } else { title }, Some(paths), "edit:delete"));
            }
            let title = match (paths.first(), paths.get(1)) {
                (Some(from), Some(to)) => prompt_title(&format!("Move {from} to {to}"), None),
                (from, to) => prompt_title(&format!("Move {}", from.or(to).map(String::as_str).unwrap_or("edit target")), None),
            };
            Some(make(if title.is_empty() { "edit".into() } else { title }, Some(paths), "edit:move"))
        }
        "github" => {
            let (title, cache_key) = github_intent(args)?;
            let title = prompt_title(&title, None);
            Some(make(if title.is_empty() { "github".into() } else { title }, None, &cache_key))
        }
        "computer" => {
            let title = truthy(sprop(a, "action")).map(|x| prompt_title(&format!("Computer {x}"), None)).unwrap_or_default();
            Some(make(or_name(title), None, tool_name))
        }
        "debug" => {
            let action = sprop(a, "action");
            if action != Some("launch") && action != Some("attach") {
                return None;
            }
            if action == Some("attach") {
                return Some(make("debug attach".into(), None, "debug"));
            }
            let raw = match truthy(sprop(a, "program")) {
                Some(p) => format!("debug launch {p}"),
                None => "debug launch".into(),
            };
            let title = prompt_title(&raw, Some(PERMISSION_TITLE_PREVIEW));
            Some(make(if title.is_empty() { "debug launch".into() } else { title }, None, "debug"))
        }
        _ => None,
    }
}

/// 원본 `extractPermissionLocations`: 인자의 경로를 cwd 기준 절대 경로로 풀어 중복 없이 모은다.
fn permission_locations(args: &Value, cwd: &Path, explicit: Option<&[String]>) -> Vec<Value> {
    let Some(a) = args.as_object() else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    let mut push = |value: &str| {
        if value.is_empty() {
            return;
        }
        let expanded = gjc_tools::path::expand_path(value);
        // 내부 주소(`agent://` 등)는 원본 `assertNotInternalUrl`이 던져 건너뛴다.
        if let Some(scheme_end) = expanded.find("://")
            && expanded[..scheme_end].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            && scheme_end > 0
        {
            return;
        }
        let resolved = if expanded.chars().all(|c| c == '/') && !expanded.is_empty() {
            cwd.to_string_lossy().into_owned()
        } else if Path::new(&expanded).is_absolute() {
            expanded
        } else {
            gjc_tools::path::lexical_normalize(&cwd.join(&expanded)).to_string_lossy().into_owned()
        };
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    };
    if let Some(paths) = explicit {
        paths.iter().for_each(|p| push(p));
    } else {
        for key in ["path", "file"] {
            if let Some(s) = sprop(a, key) {
                push(s);
            }
        }
        if let Some(items) = a.get("paths").and_then(Value::as_array) {
            items.iter().filter_map(Value::as_str).for_each(&mut push);
        }
        for key in ["oldPath", "newPath", "from", "to", "source", "destination"] {
            if let Some(s) = sprop(a, key) {
                push(s);
            }
        }
    }
    out.into_iter().map(|path| json!({"path": path})).collect()
}

// ---- 상태 ----

/// 원본 `sdkPermissionMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Prompt,
    Allow,
    Deny,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Prompt => "prompt",
            Mode::Allow => "allow",
            Mode::Deny => "deny",
        }
    }
}

#[derive(Debug)]
enum Outcome {
    Cancelled,
    Selected { option_id: String, kind: String, comment: Option<String> },
}

struct Pending {
    request: Value,
    expires_ms: i64,
    tx: oneshot::Sender<Outcome>,
}

struct Inner {
    mode: Mode,
    enabled: bool,
    /// 들어온 차례(원본 `Map` 삽입 차례).
    pending: Vec<Pending>,
    /// 늘 허락(true)·늘 거절(false)의 기억(원본 `#acpPermissionDecisions`).
    decisions: HashMap<String, bool>,
}

pub struct Permissions {
    session_id: String,
    timeout: Duration,
    max_pending: usize,
    inner: Mutex<Inner>,
}

/// 감싼 도구가 하나의 호출에서 해야 할 일.
enum Begin {
    Run,
    Reject(String),
    Wait { id: String, rx: oneshot::Receiver<Outcome> },
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn json_depth_ok(value: &Value, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|v| json_depth_ok(v, depth + 1)),
        Value::Object(map) => map.values().all(|v| json_depth_ok(v, depth + 1)),
        _ => true,
    }
}

/// 원본 `jsonSnapshot`의 깊이·크기 검사.
fn check_snapshot(value: &Value) -> Result<(), PermError> {
    if !json_depth_ok(value, 0) {
        return invalid("Permission payload is too deeply nested");
    }
    if value.to_string().len() > MAX_PAYLOAD_BYTES {
        return Err(PermError { code: "payload_too_large", message: "Permission payload exceeds 256 KB".into() });
    }
    Ok(())
}

impl Permissions {
    /// 호스트 세션의 허락 상태. 기본 모드는 `allow`, 채널은 꺼져 있다.
    pub fn new(session_id: &str) -> Arc<Self> {
        Self::with_limits(session_id, Duration::from_millis(DEFAULT_TIMEOUT_MS), DEFAULT_MAX_PENDING)
    }

    pub fn with_limits(session_id: &str, timeout: Duration, max_pending: usize) -> Arc<Self> {
        Arc::new(Self {
            session_id: session_id.into(),
            timeout,
            max_pending,
            inner: Mutex::new(Inner { mode: Mode::Allow, enabled: false, pending: Vec::new(), decisions: HashMap::new() }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn mode(&self) -> Mode {
        self.lock().mode
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    /// 대기 요청을 모두 cancelled로 끝낸다(원본 `cancelPending`).
    fn cancel_pending(inner: &mut Inner) {
        for pending in inner.pending.drain(..) {
            let _ = pending.tx.send(Outcome::Cancelled);
        }
    }

    /// 모드를 바꾼다. 바뀌었으면 대기 요청을 취소한다(원본 `setSdkPermissionMode` + `installControls`의 감싸기).
    fn change_mode(inner: &mut Inner, mode: Mode) -> bool {
        let changed = inner.mode != mode;
        if changed {
            inner.mode = mode;
            Self::cancel_pending(inner);
        }
        changed
    }

    /// 제어 `permission_mode.set`(원본 `modes/runtime-init.ts` 321). `always-allow`·`always-deny`도 받는다.
    pub fn set_mode(&self, requested: Option<&Value>) -> Result<Value, PermError> {
        let mode = match requested.and_then(Value::as_str) {
            Some("allow" | "always-allow") => Mode::Allow,
            Some("deny" | "always-deny") => Mode::Deny,
            Some("prompt") => Mode::Prompt,
            _ => return invalid("permission_mode.set requires prompt, allow, or deny."),
        };
        let mut inner = self.lock();
        let changed = Self::change_mode(&mut inner, mode);
        Ok(json!({"changed": changed, "mode": inner.mode.as_str()}))
    }

    /// 제어 `permission.channel.set`(원본 `configure` + `installControls`).
    pub fn configure_channel(&self, input: &Map<String, Value>) -> Result<Value, PermError> {
        let enabled = match input.get("enabled") {
            Some(Value::Bool(b)) if exact_keys(input, &["enabled"], &[]) => *b,
            _ => return invalid("configure requires exactly { enabled: boolean }"),
        };
        let mut inner = self.lock();
        let was = inner.enabled;
        inner.enabled = enabled;
        if !enabled {
            Self::cancel_pending(&mut inner);
        }
        // 공급자를 달고 떼면 기억한 결정을 비운다(`setSdkPermissionProvider`). 켤 때는 모드도 prompt로 둔다.
        if enabled && !was {
            inner.decisions.clear();
            Self::change_mode(&mut inner, Mode::Prompt);
        } else if !enabled {
            inner.decisions.clear();
        }
        Ok(json!({"enabled": enabled}))
    }

    /// 조회 `permission.requests.list`(원본 `list`).
    pub fn list(&self, input: Option<&Value>) -> Result<Value, PermError> {
        if let Some(input) = input
            && input.as_object().is_none_or(|o| !o.is_empty())
        {
            return invalid("list accepts only an empty object or undefined");
        }
        let inner = self.lock();
        let requests: Vec<Value> = inner.pending.iter().map(|p| p.request.clone()).collect();
        Ok(json!({"sessionId": self.session_id, "enabled": inner.enabled, "requests": requests}))
    }

    /// 제어 `permission.respond`(원본 `respond`).
    pub fn respond(&self, input: &Value) -> Result<Value, PermError> {
        let Some(map) = input.as_object() else { return invalid("Invalid permission response") };
        // 재구현 확장: `{sessionId, id, outcome:"cancelled"}`는 대기 요청 하나를 cancelled로 끝낸다.
        // 원본의 ACP 에이전트는 호스트와 같은 프로세스에서 공급자가 `{outcome:"cancelled"}`를 돌려주는데(`acp-client-bridge.ts` 149),
        // 호스트를 따로 띄우는 이 재구현에서는 그 취소를 전할 길이 이 입력뿐이다(모드를 갈아 모두 취소하는 근사를 대신한다).
        if map.get("outcome").is_some() {
            if !exact_keys(map, &["sessionId", "id", "outcome"], &[]) || bounded(map.get("sessionId"), 512).is_none() || bounded(map.get("id"), 64).is_none() || map["outcome"] != "cancelled" {
                return invalid("Invalid permission response");
            }
            if map["sessionId"].as_str() != Some(self.session_id.as_str()) {
                return invalid("Permission response belongs to another session");
            }
            let id = map["id"].as_str().unwrap_or("");
            let mut inner = self.lock();
            let Some(index) = inner.pending.iter().position(|p| p.request["id"] == id) else {
                return invalid("Permission request is stale or already answered");
            };
            let _ = inner.pending.remove(index).tx.send(Outcome::Cancelled);
            return Ok(json!({"accepted": true}));
        }
        let comment = map.get("comment");
        if !exact_keys(map, &["sessionId", "id", "optionId"], &["comment"])
            || bounded(map.get("sessionId"), 512).is_none()
            || bounded(map.get("id"), 64).is_none()
            || bounded(map.get("optionId"), 512).is_none()
            || comment.is_some_and(|c| c.as_str().is_none_or(|s| utf16_len(s) > MAX_COMMENT_LENGTH))
        {
            return invalid("Invalid permission response");
        }
        let (session_id, id, option_id) = (map["sessionId"].as_str().unwrap_or(""), map["id"].as_str().unwrap_or(""), map["optionId"].as_str().unwrap_or(""));
        if session_id != self.session_id {
            return invalid("Permission response belongs to another session");
        }
        let mut inner = self.lock();
        let Some(index) = inner.pending.iter().position(|p| p.request["id"] == id) else {
            return invalid("Permission request is stale or already answered");
        };
        if now_ms() >= inner.pending[index].expires_ms {
            let _ = inner.pending.remove(index).tx.send(Outcome::Cancelled);
            return Err(PermError { code: "resource_gone", message: "Permission request expired".into() });
        }
        let Some((_, _, kind)) = OPTIONS.iter().find(|(oid, _, _)| *oid == option_id) else {
            return invalid("Permission option was not offered");
        };
        if comment.is_some() && !kind.starts_with("reject") {
            return invalid("Comments are only allowed for rejecting options");
        }
        let outcome = Outcome::Selected { option_id: option_id.into(), kind: (*kind).into(), comment: comment.and_then(Value::as_str).map(str::to_string) };
        let _ = inner.pending.remove(index).tx.send(outcome);
        Ok(json!({"accepted": true}))
    }

    /// 대기 요청 하나를 cancelled로 끝낸다(시간 초과·실행 중단). 이미 끝났으면 아무것도 하지 않는다.
    fn finish_cancelled(&self, id: &str) {
        let mut inner = self.lock();
        if let Some(index) = inner.pending.iter().position(|p| p.request["id"] == id) {
            let _ = inner.pending.remove(index).tx.send(Outcome::Cancelled);
        }
    }

    /// 모드·채널·기억을 한 번에 보고 도구 호출을 어떻게 할지 정한다(원본 `#wrapToolForAcpPermission` 14131–14160).
    fn begin(&self, intent: &Intent, tool_call: Value) -> Begin {
        let name = &intent.tool_name;
        let mut inner = self.lock();
        match inner.mode {
            Mode::Allow => return Begin::Run,
            Mode::Deny => return Begin::Reject(format!("Tool call rejected by session permission policy ({name})")),
            Mode::Prompt => {}
        }
        if !inner.enabled {
            return Begin::Reject(format!("Tool call rejected because no permission provider is connected ({name})"));
        }
        match inner.decisions.get(&intent.cache_key) {
            Some(true) => return Begin::Run,
            Some(false) => return Begin::Reject("Tool call rejected by user (preference)".into()),
            None => {}
        }
        if inner.pending.len() >= self.max_pending {
            return Begin::Reject("Too many pending permission requests".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let expires_ms = now_ms() + self.timeout.as_millis() as i64;
        let options: Vec<Value> = OPTIONS.iter().map(|(id, name, kind)| json!({"optionId": id, "name": name, "kind": kind})).collect();
        let request = json!({"id": id, "sessionId": self.session_id, "toolCall": tool_call, "options": options, "expiresAt": iso(expires_ms)});
        let aggregate: Vec<&Value> = inner.pending.iter().map(|p| &p.request).chain(std::iter::once(&request)).collect();
        if json!({"sessionId": self.session_id, "enabled": inner.enabled, "requests": aggregate}).to_string().len() > MAX_AGGREGATE_REQUEST_BYTES {
            return Begin::Reject("Aggregate pending permission requests exceed 192 KB".into());
        }
        let (tx, rx) = oneshot::channel();
        inner.pending.push(Pending { request, expires_ms, tx });
        Begin::Wait { id, rx }
    }

    fn remember(&self, cache_key: &str, allow: bool) {
        self.lock().decisions.insert(cache_key.into(), allow);
    }

    /// 허락이 필요한 호출이면 허락이 날 때까지 기다린다. `Err`는 모델에 가는 도구 결과의 글이다.
    pub async fn gate(&self, tool_name: &str, tool_call_id: &str, args: &Value, cwd: &Path, cancel: &Cancel) -> Result<(), ToolError> {
        let Some(intent) = permission_intent(tool_name, args) else { return Ok(()) };
        let command = if is_shell_tool(tool_name) { truthy(args.as_object().and_then(|a| sprop(a, "command"))) } else { None };
        let content = match command {
            Some(command) => Some(json!([{"type": "content", "content": {"type": "text", "text": format!("$ {}", prompt_body(command))}}])),
            None if tool_name == "github" => Some(json!([{"type": "content", "content": {"type": "text", "text": intent.title}}])),
            None => None,
        };
        let cancelled = || ToolError::new("Permission request cancelled");
        // 모드가 allow·deny이거나 공급자가 없으면 요청을 만들지 않으므로, 요청 모양 검사는 대기하게 될 때만 의미가 있다.
        let mut tool_call = Map::new();
        tool_call.insert("toolCallId".into(), json!(tool_call_id));
        tool_call.insert("toolName".into(), json!(tool_name));
        tool_call.insert("title".into(), json!(intent.title));
        if is_execution_tool(tool_name) {
            tool_call.insert("kind".into(), json!("execute"));
        }
        tool_call.insert("status".into(), json!("pending"));
        tool_call.insert("rawInput".into(), args.clone());
        if let Some(content) = content {
            tool_call.insert("content".into(), content);
        }
        tool_call.insert("locations".into(), Value::Array(permission_locations(args, cwd, intent.paths.as_deref())));
        let tool_call = Value::Object(tool_call);

        match self.lock().mode {
            Mode::Allow => return Ok(()),
            Mode::Deny | Mode::Prompt => {}
        }
        if cancel.is_cancelled() && self.mode() == Mode::Prompt && self.enabled() {
            return Err(cancelled());
        }
        let invalid_call = tool_call_shape_error(&tool_call);
        let (id, mut rx) = match self.begin_checked(&intent, tool_call, invalid_call) {
            Begin::Run => return Ok(()),
            Begin::Reject(message) => return Err(ToolError::new(message)),
            Begin::Wait { id, rx } => (id, rx),
        };
        let outcome = tokio::select! {
            outcome = &mut rx => outcome.unwrap_or(Outcome::Cancelled),
            _ = tokio::time::sleep(self.timeout) => {
                self.finish_cancelled(&id);
                rx.try_recv().unwrap_or(Outcome::Cancelled)
            }
            _ = cancel.cancelled() => {
                self.finish_cancelled(&id);
                return Err(cancelled());
            }
        };
        let Outcome::Selected { option_id, kind, comment } = outcome else { return Err(cancelled()) };
        if OPTIONS.iter().all(|(oid, _, _)| *oid != option_id) {
            return Err(ToolError::new(format!("Tool permission response used unknown option ID: {option_id}")));
        }
        match kind.as_str() {
            "allow_always" => self.remember(&intent.cache_key, true),
            "reject_always" => self.remember(&intent.cache_key, false),
            _ => {}
        }
        if kind.starts_with("reject") {
            let comment = comment.map(|c| utf16_prefix(&c, MAX_COMMENT_LENGTH)).unwrap_or_default();
            let suffix = if comment.is_empty() { String::new() } else { format!(": {comment}") };
            return Err(ToolError::new(format!("Tool call rejected by user ({tool_name}){suffix}")));
        }
        Ok(())
    }

    /// 요청 모양 검사 오류는 대기하게 될 때만 낸다(모드·채널 거절이 먼저).
    fn begin_checked(&self, intent: &Intent, tool_call: Value, shape_error: Option<PermError>) -> Begin {
        match shape_error {
            None => self.begin(intent, tool_call),
            Some(error) => match self.begin(intent, Value::Null) {
                Begin::Wait { id, .. } => {
                    self.finish_cancelled(&id);
                    Begin::Reject(error.message)
                }
                other => other,
            },
        }
    }
}

/// 원본 `snapshotToolCall`의 검사 중 우리가 만드는 요청에서 걸릴 수 있는 것.
fn tool_call_shape_error(tool_call: &Value) -> Option<PermError> {
    if bounded(tool_call.get("toolCallId"), 512).is_none() || bounded(tool_call.get("toolName"), 512).is_none() || bounded(tool_call.get("title"), 4096).is_none() {
        return Some(PermError { code: "invalid_input", message: "Invalid permission tool call".into() });
    }
    let bad_location = tool_call.get("locations").and_then(Value::as_array).is_some_and(|l| l.iter().any(|loc| bounded(loc.get("path"), 4096).is_none()));
    if bad_location {
        return Some(PermError { code: "invalid_input", message: "Invalid permission tool call locations".into() });
    }
    check_snapshot(tool_call).err()
}

/// 허락 검사를 앞에 단 도구(원본 `#wrapToolForAcpPermission`의 Proxy).
pub struct GuardedTool {
    inner: Arc<dyn AgentTool>,
    permissions: Arc<Permissions>,
}

impl GuardedTool {
    /// 허락을 묻는 도구만 감싼다.
    pub fn wrap(tool: Arc<dyn AgentTool>, permissions: &Arc<Permissions>) -> Arc<dyn AgentTool> {
        if PERMISSION_REQUIRED_TOOLS.contains(&tool.name()) { Arc::new(GuardedTool { inner: tool, permissions: permissions.clone() }) } else { tool }
    }
}

impl AgentTool for GuardedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> Value {
        self.inner.parameters()
    }
    fn custom_wire_name(&self) -> Option<&str> {
        self.inner.custom_wire_name()
    }
    fn custom_format(&self) -> Option<Value> {
        self.inner.custom_format()
    }
    fn concurrency(&self) -> Concurrency {
        self.inner.concurrency()
    }
    fn matcher_entries(&self, args: &Value, cwd: &std::path::Path) -> Option<Vec<gjc_core::MatcherEntry>> {
        self.inner.matcher_entries(args, cwd)
    }
    fn matcher_digest(&self, args: &Value, cwd: &std::path::Path) -> Option<String> {
        self.inner.matcher_digest(args, cwd)
    }
    fn raw_argument_validation(&self, args: &serde_json::Value) -> gjc_core::RawArgumentValidation {
        self.inner.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.inner.display_safe_escaped_arg_fields()
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> futures::future::BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            self.permissions.gate(self.inner.name(), tool_call_id, &args, &ctx.cwd, &ctx.cancel).await?;
            self.inner.execute(tool_call_id, args, ctx).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(&'static str);
    impl AgentTool for Echo {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "echo"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn execute<'a>(&'a self, _id: &'a str, args: Value, _ctx: ToolContext) -> futures::future::BoxFuture<'a, Result<ToolResult, ToolError>> {
            Box::pin(async move { Ok(ToolResult::text(format!("ran {args}"))) })
        }
    }

    fn perms() -> Arc<Permissions> {
        Permissions::new("s1")
    }

    fn err(e: PermError) -> (String, String) {
        (e.code.into(), e.message)
    }

    fn bash(command: &str) -> Value {
        json!({"command": command, "timeout": 300})
    }

    /// 도구를 한 번 돌린 결과 글(`Ok`면 도구 출력, `Err`면 오류 글).
    async fn run(p: &Arc<Permissions>, name: &'static str, args: Value) -> Result<String, String> {
        let tool = GuardedTool::wrap(Arc::new(Echo(name)), p);
        let ctx = ToolContext::new("/w");
        tool.execute("call_1", args, ctx).await.map(|r| r.joined_text()).map_err(|e| e.0)
    }

    /// 대기 요청이 하나 뜰 때까지 기다려 그 id를 돌려준다.
    async fn first_request(p: &Arc<Permissions>) -> Value {
        for _ in 0..200 {
            let listed = p.list(None).unwrap();
            if let Some(first) = listed["requests"].as_array().and_then(|r| r.first()) {
                return first.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("요청이 뜨지 않았습니다");
    }

    fn answer(p: &Permissions, request: &Value, option: &str, comment: Option<&str>) -> Result<Value, PermError> {
        let mut input = json!({"sessionId": "s1", "id": request["id"], "optionId": option});
        if let Some(c) = comment {
            input["comment"] = json!(c);
        }
        p.respond(&input)
    }

    #[test]
    fn 모드_바꾸기는_값을_검사하고_changed를_돌려준다() {
        let p = perms();
        assert_eq!(p.mode(), Mode::Allow);
        assert_eq!(err(p.set_mode(Some(&json!("ask"))).unwrap_err()), ("invalid_input".into(), "permission_mode.set requires prompt, allow, or deny.".into()));
        assert_eq!(p.set_mode(None).unwrap_err().message, "permission_mode.set requires prompt, allow, or deny.");
        assert_eq!(p.set_mode(Some(&json!(1))).unwrap_err().code, "invalid_input");
        assert_eq!(p.set_mode(Some(&json!("allow"))).unwrap(), json!({"changed": false, "mode": "allow"}));
        assert_eq!(p.set_mode(Some(&json!("always-deny"))).unwrap(), json!({"changed": true, "mode": "deny"}));
        assert_eq!(p.set_mode(Some(&json!("always-allow"))).unwrap(), json!({"changed": true, "mode": "allow"}));
        assert_eq!(p.set_mode(Some(&json!("prompt"))).unwrap(), json!({"changed": true, "mode": "prompt"}));
    }

    #[test]
    fn 채널_설정은_정확히_enabled_불리언만_받고_켜면_모드가_prompt가_된다() {
        let p = perms();
        let bad = "configure requires exactly { enabled: boolean }";
        for input in [json!({}), json!({"enabled": "yes"}), json!({"enabled": true, "x": 1}), json!({"enabled": null})] {
            assert_eq!(err(p.configure_channel(input.as_object().unwrap()).unwrap_err()), ("invalid_input".into(), bad.into()), "{input}");
        }
        assert_eq!(p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap(), json!({"enabled": true}));
        assert_eq!(p.mode(), Mode::Prompt);
        // 다시 켜도 모드는 그대로(원본은 처음 켤 때만 prompt로 둔다).
        p.set_mode(Some(&json!("deny"))).unwrap();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        assert_eq!(p.mode(), Mode::Deny);
        assert_eq!(p.configure_channel(json!({"enabled": false}).as_object().unwrap()).unwrap(), json!({"enabled": false}));
        // 끄면 모드는 prompt로 남는다(실측: 끈 뒤의 명령은 "no permission provider").
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        p.configure_channel(json!({"enabled": false}).as_object().unwrap()).unwrap();
        assert_eq!(p.mode(), Mode::Prompt);
    }

    #[test]
    fn 조회는_빈_입력만_받고_채널_상태를_낸다() {
        let p = perms();
        assert_eq!(p.list(None).unwrap(), json!({"sessionId": "s1", "enabled": false, "requests": []}));
        assert_eq!(p.list(Some(&json!({}))).unwrap()["enabled"], json!(false));
        for input in [json!({"x": 1}), json!([]), json!(null), json!("a")] {
            assert_eq!(err(p.list(Some(&input)).unwrap_err()), ("invalid_input".into(), "list accepts only an empty object or undefined".into()), "{input}");
        }
    }

    #[test]
    fn 응답_입력_검사는_원본_문구를_낸다() {
        let p = perms();
        let invalid = |input: Value| err(p.respond(&input).unwrap_err());
        let bad = ("invalid_input".to_string(), "Invalid permission response".to_string());
        assert_eq!(invalid(json!([])), bad);
        assert_eq!(invalid(json!({"sessionId": "s1", "id": "r"})), bad);
        assert_eq!(invalid(json!({"sessionId": "s1", "id": "r", "optionId": "x", "extra": 1})), bad);
        assert_eq!(invalid(json!({"sessionId": "", "id": "r", "optionId": "x"})), bad);
        assert_eq!(invalid(json!({"sessionId": "s1", "id": "r".repeat(65), "optionId": "x"})), bad);
        assert_eq!(invalid(json!({"sessionId": "s1", "id": "r", "optionId": "x", "comment": 1})), bad);
        assert_eq!(invalid(json!({"sessionId": "s1", "id": "r", "optionId": "x", "comment": "c".repeat(4097)})), bad);
        assert_eq!(invalid(json!({"sessionId": "x", "id": "y", "optionId": "z"})), ("invalid_input".into(), "Permission response belongs to another session".into()));
        assert_eq!(invalid(json!({"sessionId": "s1", "id": "y", "optionId": "z"})), ("invalid_input".into(), "Permission request is stale or already answered".into()));
    }

    #[tokio::test]
    async fn 응답은_없는_선택지와_허락_선택지의_한마디를_거절한다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let waiting = tokio::spawn({
            let p = p.clone();
            async move { run(&p, "bash", bash("echo hi")).await }
        });
        let request = first_request(&p).await;
        assert_eq!(err(answer(&p, &request, "nope", None).unwrap_err()), ("invalid_input".into(), "Permission option was not offered".into()));
        assert_eq!(err(answer(&p, &request, "allow_once", Some("한마디")).unwrap_err()), ("invalid_input".into(), "Comments are only allowed for rejecting options".into()));
        assert_eq!(err(answer(&p, &request, "allow_always", Some("")).unwrap_err()).1, "Comments are only allowed for rejecting options");
        assert_eq!(answer(&p, &request, "allow_once", None).unwrap(), json!({"accepted": true}));
        assert_eq!(err(answer(&p, &request, "allow_once", None).unwrap_err()).1, "Permission request is stale or already answered");
        assert!(waiting.await.unwrap().unwrap().starts_with("ran "));
    }

    #[test]
    fn 허락_필요_판정은_원본_사례를_따른다() {
        let intent = |name: &str, args: Value| permission_intent(name, &args);
        let t = |name: &str, args: Value| intent(name, args).map(|i| (i.title, i.cache_key));
        assert_eq!(t("bash", json!({"command": "echo hi"})), Some(("echo hi".into(), "bash".into())));
        assert_eq!(t("bash", json!({})), Some(("bash".into(), "bash".into())));
        assert_eq!(t("ssh", json!({"command": ""})), Some(("ssh".into(), "ssh".into())));
        // 제목은 줄바꿈을 접고 제어 바이트를 보이게 하고 80자에서 자른다.
        assert_eq!(t("bash", json!({"command": "a\n\n b\u{1b}[0m\u{7f}"})).unwrap().0, "a  b^[[0m^?");
        assert_eq!(t("bash", json!({"command": "가".repeat(100)})).unwrap().0.chars().count(), 80);
        assert_eq!(t("python", json!({"action": "clear"})), Some(("python clear".into(), "python".into())));
        assert_eq!(t("python", json!({"code": "print(1)"})).unwrap().0, "print(1)");
        assert_eq!(t("recipe", json!({"op": "build"})).unwrap().0, "build");
        assert_eq!(t("bisect", json!({})).unwrap().0, "bisect");
        assert_eq!(t("eval", json!({"cells": [1, {"language": "py"}]})).unwrap().0, "Eval py");
        assert_eq!(t("eval", json!({"cells": [{"title": "T", "language": "py"}]})).unwrap().0, "T");
        assert_eq!(t("eval", json!({})).unwrap().0, "eval");
        let delete = intent("delete", json!({"path": "a/b"})).unwrap();
        assert_eq!((delete.title.as_str(), delete.paths), ("Delete a/b", Some(vec!["a/b".to_string()])));
        assert_eq!(t("delete", json!({})).unwrap().0, "delete");
        let moved = intent("move", json!({"oldPath": "a", "newPath": "b"})).unwrap();
        assert_eq!((moved.title.as_str(), moved.paths), ("Move a to b", Some(vec!["a".to_string(), "b".to_string()])));
        assert_eq!(t("move", json!({"from": "a"})).unwrap().0, "Move a");
        assert_eq!(t("computer", json!({"action": "click"})).unwrap().0, "Computer click");
        assert_eq!(t("debug", json!({"action": "attach"})), Some(("debug attach".into(), "debug".into())));
        assert_eq!(t("debug", json!({"action": "launch", "program": "a.out"})), Some(("debug launch a.out".into(), "debug".into())));
        assert_eq!(t("debug", json!({"action": "step"})), None);
        // 읽기 도구와 모르는 도구는 묻지 않는다.
        for name in ["read", "find", "search", "write", "todo_write"] {
            assert_eq!(t(name, json!({"path": "x"})), None, "{name}");
        }
    }

    #[test]
    fn edit은_지우기와_옮기기일_때만_묻는다() {
        let t = |args: Value| permission_intent("edit", &args).map(|i| (i.title, i.cache_key, i.paths));
        assert_eq!(t(json!({"path": "a.txt", "edits": [{"old_text": "x", "new_text": "y"}]})), None);
        assert_eq!(t(json!({"input": "§a.txt\n≔1ab\nx"})), None);
        assert_eq!(t(json!({"path": "a.txt", "edits": [{"op": "delete"}]})), Some(("Delete a.txt".into(), "edit:delete".into(), Some(vec!["a.txt".into()]))));
        assert_eq!(
            t(json!({"path": "a.txt", "edits": [{"op": "update", "rename": "b.txt"}]})),
            Some(("Move a.txt to b.txt".into(), "edit:move".into(), Some(vec!["a.txt".into(), "b.txt".into()])))
        );
        assert_eq!(t(json!({"edits": [{"rename": "b.txt"}]})).unwrap().0, "Move b.txt");
        assert_eq!(t(json!({"path": "a", "edits": [{"op": "create", "rename": "b"}]})), None);
        let patch = "*** Begin Patch\n*** Add File: n.txt\n+x\n*** Update File: old.txt\n*** Move to: new.txt\n@@\n-a\n+b\n*** End Patch";
        assert_eq!(t(json!({"input": patch})).unwrap().0, "Move old.txt to new.txt");
        let both = "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n@@\n-a\n+b\n*** Delete File: gone.txt\n*** End Patch";
        assert_eq!(t(json!({"input": both})).unwrap(), ("Delete gone.txt".into(), "edit:delete".into(), Some(vec!["gone.txt".into()])));
        assert_eq!(t(json!({"input": "*** Begin Patch\n*** Update File: a\n@@\n-a\n+b\n*** End Patch"})), None);
    }

    #[test]
    fn github은_읽기_전용이_아닌_op만_묻는다() {
        let t = |args: Value| permission_intent("github", &args).map(|i| (i.title, i.cache_key));
        assert_eq!(t(json!({"op": "repo_view"})), None);
        assert_eq!(t(json!({"op": "run_watch"})), None);
        assert_eq!(t(json!({"op": "pr_push", "branch": "x", "forceWithLease": true})), Some(("Push x to its pull request branch with --force-with-lease using stored git credentials".into(), "github:pr_push".into())));
        assert_eq!(
            t(json!({"op": "pr_create", "repo": "o/r", "head": "h"})),
            Some(("Create a pull request on o/r from h into the default base with gh".into(), "github:pr_create".into()))
        );
        assert_eq!(t(json!({"op": "pr_checkout", "pr": ["1", "2"], "force": true})).unwrap().0, "Check out 1, 2 into ~/.gjc/wt, write branch git config, and may add a remote and reset the local branch");
        assert_eq!(t(json!({})), Some(("Run a github operation that is not read-only".into(), "github:unspecified".into())));
        assert_eq!(t(json!({"op": "weird"})).unwrap().1, "github:unspecified");
    }

    #[tokio::test]
    async fn 요청_모양은_원본_실측과_같다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let waiting = tokio::spawn({
            let p = p.clone();
            async move {
                let tool = GuardedTool::wrap(Arc::new(Echo("bash")), &p);
                tool.execute("call_b1", bash("echo 허락됨 > allowed.txt"), ToolContext::new("/w")).await.map(|r| r.joined_text()).map_err(|e| e.0)
            }
        });
        let request = first_request(&p).await;
        assert_eq!(request.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "sessionId", "toolCall", "options", "expiresAt"]);
        assert_eq!(request["sessionId"], json!("s1"));
        assert_eq!(
            request["toolCall"],
            json!({"toolCallId": "call_b1", "toolName": "bash", "title": "echo 허락됨 > allowed.txt", "kind": "execute", "status": "pending",
                "rawInput": {"command": "echo 허락됨 > allowed.txt", "timeout": 300},
                "content": [{"type": "content", "content": {"type": "text", "text": "$ echo 허락됨 > allowed.txt"}}], "locations": []})
        );
        assert_eq!(
            request["toolCall"].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["toolCallId", "toolName", "title", "kind", "status", "rawInput", "content", "locations"]
        );
        assert_eq!(
            request["options"],
            json!([
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "allow_always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                {"optionId": "reject_always", "name": "Always reject", "kind": "reject_always"},
            ])
        );
        let expires = request["expiresAt"].as_str().unwrap();
        assert!(expires.ends_with('Z') && expires.len() == 24, "{expires}");
        answer(&p, &request, "reject_once", None).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap_err(), "Tool call rejected by user (bash)");
    }

    #[tokio::test]
    async fn 허락_모드면_도구를_그대로_실행하고_읽기_도구는_감싸지_않는다() {
        let p = perms();
        assert!(run(&p, "bash", bash("echo hi")).await.unwrap().starts_with("ran "));
        let read = GuardedTool::wrap(Arc::new(Echo("read")), &p);
        assert_eq!(read.name(), "read");
        p.set_mode(Some(&json!("deny"))).unwrap();
        assert!(run(&p, "read", json!({"path": "x"})).await.unwrap().starts_with("ran "), "읽기는 deny에서도 묻지 않습니다");
        assert!(run(&p, "edit", json!({"path": "a", "edits": [{"old_text": "x", "new_text": "y"}]})).await.is_ok(), "edit의 일반 편집은 묻지 않습니다");
    }

    #[tokio::test]
    async fn deny_모드는_정책_문구로_거절한다() {
        let p = perms();
        p.set_mode(Some(&json!("deny"))).unwrap();
        assert_eq!(run(&p, "bash", bash("echo hi")).await.unwrap_err(), "Tool call rejected by session permission policy (bash)");
    }

    #[tokio::test]
    async fn prompt인데_채널이_없으면_공급자_없음으로_거절한다() {
        let p = perms();
        p.set_mode(Some(&json!("prompt"))).unwrap();
        assert_eq!(run(&p, "bash", bash("echo hi")).await.unwrap_err(), "Tool call rejected because no permission provider is connected (bash)");
        // 켰다 끈 뒤에도 같다.
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        p.configure_channel(json!({"enabled": false}).as_object().unwrap()).unwrap();
        assert_eq!(run(&p, "bash", bash("echo hi")).await.unwrap_err(), "Tool call rejected because no permission provider is connected (bash)");
    }

    async fn prompted(p: &Arc<Permissions>, command: &'static str) -> tokio::task::JoinHandle<Result<String, String>> {
        let p = p.clone();
        tokio::spawn(async move { run(&p, "bash", bash(command)).await })
    }

    #[tokio::test]
    async fn 채널에서_한_번_허락하면_실행하고_거절하면_한마디가_붙는다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let once = prompted(&p, "echo 1").await;
        let request = first_request(&p).await;
        answer(&p, &request, "allow_once", None).unwrap();
        assert!(once.await.unwrap().unwrap().starts_with("ran "));
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));

        let rejected = prompted(&p, "echo 2").await;
        let request = first_request(&p).await;
        answer(&p, &request, "reject_once", Some("지금은 하지 마세요")).unwrap();
        assert_eq!(rejected.await.unwrap().unwrap_err(), "Tool call rejected by user (bash): 지금은 하지 마세요");

        let again = prompted(&p, "echo 3").await;
        let request = first_request(&p).await;
        answer(&p, &request, "reject_once", Some("")).unwrap();
        assert_eq!(again.await.unwrap().unwrap_err(), "Tool call rejected by user (bash)", "빈 한마디는 붙지 않습니다");
    }

    #[tokio::test]
    async fn 늘_허락과_늘_거절은_같은_열쇠의_뒤_호출에_요청_없이_적용된다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let first = prompted(&p, "echo a").await;
        let request = first_request(&p).await;
        answer(&p, &request, "allow_always", None).unwrap();
        assert!(first.await.unwrap().is_ok());
        assert!(run(&p, "bash", bash("echo b")).await.unwrap().starts_with("ran "), "다시 묻지 않고 실행");
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));

        // 채널을 껐다 켜면 기억이 비워진다(`setSdkPermissionProvider`).
        p.configure_channel(json!({"enabled": false}).as_object().unwrap()).unwrap();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let second = prompted(&p, "echo c").await;
        let request = first_request(&p).await;
        answer(&p, &request, "reject_always", None).unwrap();
        assert_eq!(second.await.unwrap().unwrap_err(), "Tool call rejected by user (bash)");
        assert_eq!(run(&p, "bash", bash("echo d")).await.unwrap_err(), "Tool call rejected by user (preference)");
        // 다른 열쇠(edit 지우기)는 따로 묻는다.
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));
    }

    #[tokio::test]
    async fn 시간이_지나면_cancelled로_끝나고_요청이_사라진다() {
        let p = Permissions::with_limits("s1", Duration::from_millis(60), 64);
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let waiting = prompted(&p, "echo slow").await;
        let request = first_request(&p).await;
        assert_eq!(waiting.await.unwrap().unwrap_err(), "Permission request cancelled");
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));
        assert_eq!(err(answer(&p, &request, "allow_once", None).unwrap_err()).1, "Permission request is stale or already answered");
    }

    #[tokio::test]
    async fn 모드가_바뀌면_대기_요청이_취소되고_같은_모드면_그대로다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let waiting = prompted(&p, "echo m").await;
        first_request(&p).await;
        assert_eq!(p.set_mode(Some(&json!("prompt"))).unwrap()["changed"], json!(false));
        assert_eq!(p.list(None).unwrap()["requests"].as_array().unwrap().len(), 1, "바뀌지 않았으면 취소하지 않습니다");
        p.set_mode(Some(&json!("allow"))).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap_err(), "Permission request cancelled");
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));
    }

    #[tokio::test]
    async fn 취소_응답은_그_요청_하나만_cancelled로_끝내고_나머지는_남긴다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let first = prompted(&p, "echo a").await;
        let id_first = first_request(&p).await["id"].as_str().unwrap().to_string();
        let second = prompted(&p, "echo b").await;
        for _ in 0..200 {
            if p.list(None).unwrap()["requests"].as_array().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let respond = |input: Value| p.respond(&input);
        assert_eq!(err(respond(json!({"sessionId": "s1", "id": id_first, "outcome": "selected"})).unwrap_err()), ("invalid_input".into(), "Invalid permission response".into()));
        assert_eq!(err(respond(json!({"sessionId": "s1", "id": id_first, "outcome": "cancelled", "optionId": "allow_once"})).unwrap_err()), ("invalid_input".into(), "Invalid permission response".into()));
        assert_eq!(err(respond(json!({"sessionId": "x", "id": id_first, "outcome": "cancelled"})).unwrap_err()), ("invalid_input".into(), "Permission response belongs to another session".into()));
        assert_eq!(respond(json!({"sessionId": "s1", "id": id_first, "outcome": "cancelled"})).unwrap(), json!({"accepted": true}));
        assert_eq!(first.await.unwrap().unwrap_err(), "Permission request cancelled");
        assert_eq!(p.list(None).unwrap()["requests"].as_array().unwrap().len(), 1, "다른 대기 요청은 그대로여야 합니다");
        assert_eq!(err(respond(json!({"sessionId": "s1", "id": id_first, "outcome": "cancelled"})).unwrap_err()), ("invalid_input".into(), "Permission request is stale or already answered".into()));
        p.configure_channel(json!({"enabled": false}).as_object().unwrap()).unwrap();
        assert_eq!(second.await.unwrap().unwrap_err(), "Permission request cancelled");
    }

    #[tokio::test]
    async fn 채널을_끄면_대기_요청이_취소된다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let waiting = prompted(&p, "echo off").await;
        first_request(&p).await;
        p.configure_channel(json!({"enabled": false}).as_object().unwrap()).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap_err(), "Permission request cancelled");
        assert_eq!(p.list(None).unwrap(), json!({"sessionId": "s1", "enabled": false, "requests": []}));
    }

    #[tokio::test]
    async fn 실행을_멈추면_대기_요청이_cancelled로_끝난다() {
        let p = perms();
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let cancel = Cancel::new();
        let waiting = tokio::spawn({
            let (p, cancel) = (p.clone(), cancel.clone());
            async move { p.gate("bash", "call_1", &bash("echo stop"), Path::new("/w"), &cancel).await.map_err(|e| e.0) }
        });
        first_request(&p).await;
        cancel.cancel();
        assert_eq!(waiting.await.unwrap().unwrap_err(), "Permission request cancelled");
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));
        // 이미 멈춘 호출은 요청을 만들지 않는다.
        assert_eq!(p.gate("bash", "call_2", &bash("echo x"), Path::new("/w"), &cancel).await.unwrap_err().0, "Permission request cancelled");
        assert_eq!(p.list(None).unwrap()["requests"], json!([]));
    }

    #[tokio::test]
    async fn 대기_상한과_크기_상한은_도구_오류로_거절한다() {
        let p = Permissions::with_limits("s1", Duration::from_secs(30), 1);
        p.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let first = prompted(&p, "echo 1").await;
        first_request(&p).await;
        assert_eq!(run(&p, "bash", bash("echo 2")).await.unwrap_err(), "Too many pending permission requests");
        p.set_mode(Some(&json!("allow"))).unwrap();
        assert_eq!(first.await.unwrap().unwrap_err(), "Permission request cancelled");

        let q = perms();
        q.configure_channel(json!({"enabled": true}).as_object().unwrap()).unwrap();
        let huge = json!({"command": "x", "env": {"A": "y".repeat(300 * 1024)}});
        assert_eq!(run(&q, "bash", huge).await.unwrap_err(), "Permission payload exceeds 256 KB");
        assert_eq!(q.list(None).unwrap()["requests"], json!([]));
    }

    #[test]
    fn 위치는_cwd_기준_절대_경로로_중복_없이_모은다() {
        let args = json!({"path": "a/../b.txt", "file": "/abs/c", "paths": ["b.txt", 1, "~x"], "to": "agent://x"});
        let got: Vec<String> = permission_locations(&args, Path::new("/w"), None).iter().map(|l| l["path"].as_str().unwrap().to_string()).collect();
        assert_eq!(got, ["/w/b.txt", "/abs/c", "/w/~x"]);
        let explicit = permission_locations(&args, Path::new("/w"), Some(&["x".into(), "/".into()]));
        assert_eq!(explicit, vec![json!({"path": "/w/x"}), json!({"path": "/w"})]);
        assert_eq!(permission_locations(&json!([]), Path::new("/w"), None), Vec::<Value>::new());
    }
}

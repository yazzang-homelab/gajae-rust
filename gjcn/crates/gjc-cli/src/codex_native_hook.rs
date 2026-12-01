//! `gjcn codex-native-hook`: Codex CLI UserPromptSubmit/Stop 스킬 상태 훅(원본 `commands/codex-native-hook.ts`,
//! `hooks/native-skill-hook.ts`·`hooks/skill-state.ts`·`hooks/mcp-delegate-host-context.ts`·`hooks/skill-keywords.ts`).
//!
//! stdin의 JSON 페이로드를 읽어 훅 이벤트를 처리한다.
//! - UserPromptSubmit: 상태 회복 진단, MCP 위임 흐름 호스트 문맥 저장, 스킬 활성화 심기(`recordSkillActivation`),
//!   활성 ultragoal 문맥(`BLOCK_ULTRAGOAL_COMPLETION` 포함), 질문 전용 권고.
//! - Stop: `buildSkillStopOutput`. 막을 게 없으면 `{}`.
//! - 오류 기록: 신뢰된 `GJC_SESSION_ID`가 있으면 `<cwd>/.gjc/_session-<id>/logs/native-hook-<UTC 날짜>.jsonl`에 붙이고,
//!   없으면 stderr에 JSON 한 줄.
//!
//! 원본과 다른 점: 세션 파일에서 마지막 assistant 문장을 읽는 `readLatestAssistantTextFromSessionFile`은
//! 원본의 세션 트리 재구성(`buildSessionContext`) 대신 JSONL을 뒤에서 훑는 근사다(리프 해석·분기는 옮기지 않았다).

use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Map, Value, json};

use crate::workflow_state::{self, ultragoal};

const GJC_DIR: &str = ".gjc";
const SESSION_PREFIX: &str = "_session-";
const ACTIVITY_FILE: &str = ".session-activity.json";
const SKILLS: [&str; 4] = ["deep-interview", "ralplan", "ultragoal", "autoresearch"];
const PIPELINE: [&str; 3] = ["deep-interview", "ralplan", "ultragoal"];
const STOP_RELEASING: [&str; 6] = ["complete", "completed", "failed", "cancelled", "canceled", "inactive"];
const TERMINAL_PHASES: [&str; 7] = ["complete", "completed", "handoff", "failed", "cancelled", "canceled", "inactive"];

// ───────────────────────────── 입출력 ─────────────────────────────

/// 명령 진입점(원본 `runGjcNativeSkillHookCli`).
pub fn run_cli() -> ExitCode {
    let mut buf = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf).trim().to_string();
    let payload = if raw.is_empty() {
        Value::Object(Map::new())
    } else {
        match parse_json_bun(&raw) {
            Ok(v) => v,
            Err(message) => {
                let process_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                log_hook_error(&process_cwd, "native_hook_stdin_parse_error", &message);
                let out = json!({
                    "decision": "block",
                    "reason": "GJC native hook received malformed JSON input.",
                    "hookSpecificOutput": {
                        "hookEventName": "Unknown",
                        "additionalContext": format!("stdin JSON parsing failed inside gjc codex-native-hook: {message}"),
                    },
                });
                println!("{out}");
                return ExitCode::SUCCESS;
            }
        }
    };
    // 원본은 `null` 페이로드에서 속성 접근 예외로 비정상 종료한다. Bun의 충돌 기록은 옮기지 않고 종료 코드만 맞춘다.
    if payload.is_null() {
        eprintln!("\n[Uncaught Exception] TypeError: null is not an object (evaluating 't.cwd')");
        return ExitCode::from(1);
    }

    match dispatch(&payload) {
        Ok((event, output)) => {
            if let Some(out) = output {
                println!("{}", serde_json::to_string(&out).unwrap_or_default());
            } else if event.as_deref() == Some("Stop") {
                println!("{{}}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            let cwd = payload_str(&payload, &["cwd"]).filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()).unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).display().to_string());
            log_hook_error(Path::new(&cwd), "native_hook_dispatch_error", &error);
            if read_hook_event_name(&payload).as_deref() == Some("Stop") {
                let out = json!({
                    "decision": "block",
                    "reason": "GJC native Stop hook failed before normal continuation handling.",
                    "stopReason": "gjc_native_stop_dispatch_failure",
                    "systemMessage": format!("GJC native Stop hook failed before normal continuation handling. Failure: {error}"),
                });
                println!("{out}");
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
    }
}

fn payload_str<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let obj = payload.as_object()?;
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn read_hook_event_name(payload: &Value) -> Option<String> {
    let raw = payload_str(payload, &["hook_event_name", "hookEventName", "event", "name"]).unwrap_or("").trim().to_string();
    (raw == "UserPromptSubmit" || raw == "Stop").then_some(raw)
}

fn read_prompt_text(payload: &Value) -> String {
    payload_str(payload, &["prompt", "user_prompt", "userPrompt"]).unwrap_or("").trim().to_string()
}

fn read_session_id(payload: &Value) -> Option<String> {
    payload_str(payload, &["session_id", "sessionId"]).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn read_thread_id(payload: &Value) -> Option<String> {
    payload_str(payload, &["thread_id", "threadId"]).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn read_turn_id(payload: &Value) -> Option<String> {
    payload_str(payload, &["turn_id", "turnId"]).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn read_session_file(payload: &Value, cwd: &Path) -> Option<String> {
    let explicit = payload_str(payload, &["session_file", "sessionFile", "transcript_path", "transcriptPath"]).unwrap_or("").trim().to_string();
    if !explicit.is_empty() {
        return Some(explicit);
    }
    trusted_coordinator_env("GJC_SESSION_FILE", cwd)
}

// ───────────────────────────── Bun JSON 파서 오류 ─────────────────────────────

/// `JSON.parse`를 시도하고, 실패하면 Bun(JSCore)의 오류 문구를 근사한다.
fn parse_json_bun(raw: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(v) => Ok(v),
        Err(_) => Err(bun_json_error(raw)),
    }
}

/// 원본은 Bun의 `JSON Parse error: …` 문구를 그대로 싣는다. 흔한 형태를 JSCore 규칙으로 분류한다.
fn bun_json_error(src: &str) -> String {
    let prefix = "JSON Parse error: ";
    let b = src.as_bytes();
    let mut i = 0usize;
    let skip_ws = |i: &mut usize| {
        while *i < b.len() && (b[*i] as char).is_whitespace() {
            *i += 1;
        }
    };
    skip_ws(&mut i);
    if i >= b.len() {
        return format!("{prefix}Unexpected EOF");
    }
    // 맨 앞이 bareword이면 `Unexpected identifier "<단어>"`(true·false·null은 serde가 잡는다).
    if b[i].is_ascii_alphabetic() || b[i] == b'_' {
        let start = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        let word = &src[start..i];
        if !matches!(word, "true" | "false" | "null") {
            return format!("{prefix}Unexpected identifier \"{word}\"");
        }
    }
    if b[i] == b'\'' {
        return format!("{prefix}Single quotes (') are not allowed in JSON");
    }
    if b[i] == b'{' {
        return format!("{prefix}{}", object_error(src, i));
    }
    if b[i] == b'[' && src.trim_end().ends_with('[') {
        return format!("{prefix}Unexpected EOF");
    }
    if b[i] == b'[' && src.trim().len() == 1 {
        return format!("{prefix}Unexpected EOF");
    }
    // 유효한 앞부분 뒤에 쓰레기가 있으면 trailing 오류.
    format!("{prefix}Unable to parse JSON string")
}

/// `{`로 시작하는 입력의 첫 구조 오류. 반환은 `JSON Parse error:` 뒤의 문구다.
fn object_error(src: &str, open: usize) -> String {
    let b = src.as_bytes();
    let mut i = open + 1;
    let mut first_key = true;
    loop {
        while i < b.len() && (b[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            return if first_key { "Expected '}'".to_string() } else { "Unexpected EOF".to_string() };
        }
        match b[i] {
            b'}' if first_key => return "Unable to parse JSON string".to_string(),
            b'"' | b'\'' => {
                if b[i] == b'\'' {
                    return "Single quotes (') are not allowed in JSON".to_string();
                }
                // 키 문자열을 건너뛰고 콜론·값을 본다.
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
                while i < b.len() && (b[i] as char).is_whitespace() {
                    i += 1;
                }
                if i >= b.len() {
                    return "Unexpected EOF".to_string();
                }
                if b[i] != b':' {
                    return "Expected ':'".to_string();
                }
                i += 1;
                while i < b.len() && (b[i] as char).is_whitespace() {
                    i += 1;
                }
                if i >= b.len() {
                    return "Unexpected EOF".to_string();
                }
                match b[i] {
                    b'}' => return "Unexpected token '}'".to_string(),
                    b'\'' => return "Single quotes (') are not allowed in JSON".to_string(),
                    _ => {}
                }
                // 값은 대충 건너뛴다(중첩은 균형만 본다).
                let mut depth = 0i32;
                let mut in_str = false;
                let start = i;
                while i < b.len() {
                    let c = b[i];
                    if in_str {
                        if c == b'\\' {
                            i += 1;
                        } else if c == b'"' {
                            in_str = false;
                        }
                    } else {
                        match c {
                            b'"' => in_str = true,
                            b'{' | b'[' => depth += 1,
                            b'}' | b']' => {
                                if depth == 0 {
                                    break;
                                }
                                depth -= 1;
                            }
                            b',' if depth == 0 => break,
                            _ => {}
                        }
                    }
                    i += 1;
                }
                if in_str || depth != 0 {
                    return "Unexpected EOF".to_string();
                }
                if i == start {
                    return "Unexpected EOF".to_string();
                }
                // 값 뒤: `,` 또는 `}`가 와야 한다.
                while i < b.len() && (b[i] as char).is_whitespace() {
                    i += 1;
                }
                if i >= b.len() {
                    return "Expected '}'".to_string();
                }
                if b[i] == b',' {
                    first_key = false;
                    i += 1;
                    // 쉼표 뒤 키 위치에서 문자열이 아니면 속성 이름 오류.
                    let mut j = i;
                    while j < b.len() && (b[j] as char).is_whitespace() {
                        j += 1;
                    }
                    if j < b.len() && b[j] != b'"' {
                        return if b[j] == b'\'' { "Single quotes (') are not allowed in JSON".to_string() } else { "Property name must be a string literal".to_string() };
                    }
                    if j >= b.len() {
                        return "Unexpected EOF".to_string();
                    }
                    continue;
                }
                if b[i] == b'}' {
                    // 그 뒤에 쓰레기가 있으면 trailing.
                    return "Unable to parse JSON string".to_string();
                }
                return "Expected '}'".to_string();
            }
            _ => {
                return if first_key { "Expected '}'".to_string() } else { "Property name must be a string literal".to_string() };
            }
        }
    }
}

// ───────────────────────────── 세션 해석 ─────────────────────────────

fn encode_session(id: &str) -> String {
    workflow_state::encode_session(id)
}

fn session_root(cwd: &Path, session: &str) -> PathBuf {
    cwd.join(GJC_DIR).join(format!("{SESSION_PREFIX}{}", encode_session(session)))
}

fn state_dir(cwd: &Path, session: &str) -> PathBuf {
    session_root(cwd, session).join("state")
}

fn mode_path(cwd: &Path, session: &str, skill: &str) -> PathBuf {
    state_dir(cwd, session).join(format!("{skill}-state.json"))
}

fn snapshot_path(cwd: &Path, session: &str) -> PathBuf {
    state_dir(cwd, session).join("skill-active-state.json")
}

fn unsafe_session(id: &str) -> bool {
    id == "." || id == ".." || id.contains('/') || id.contains('\\')
}

/// 세션 디렉터리 이름에서 세션 아이디를 되돌린다(원본 `sessionIdFromDirName`).
fn session_id_from_dir(name: &str) -> Option<String> {
    let suffix = name.strip_prefix(SESSION_PREFIX)?;
    if suffix.is_empty() {
        return None;
    }
    percent_decode(suffix).filter(|s| !s.trim().is_empty())
}

/// `decodeURIComponent`(`.`→`%2E`는 먼저 복원)의 근사. 잘못된 퍼센트열은 실패다.
fn percent_decode(s: &str) -> Option<String> {
    let restored = s.replace("%2E", ".");
    let bytes = restored.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() + 1 || i + 2 > bytes.len() {
                return None;
            }
            let hex = |c: u8| -> Option<u8> {
                match c {
                    b'0'..=b'9' => Some(c - b'0'),
                    b'a'..=b'f' => Some(c - b'a' + 10),
                    b'A'..=b'F' => Some(c - b'A' + 10),
                    _ => None,
                }
            };
            if i + 2 >= bytes.len() {
                // `%` 하나가 끝에 있으면 decodeURIComponent는 예외.
                if i + 1 >= bytes.len() {
                    return None;
                }
            }
            let hi = hex(*bytes.get(i + 1)?)?;
            let lo = hex(*bytes.get(i + 2)?)?;
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 활동 표지의 시각(ms). 미래 표지(2분 이상 앞)는 후보가 아니다(원본 `readActivityMs`).
fn activity_ms(path: &Path) -> Option<i64> {
    let raw = fs::read_to_string(path).ok();
    if let Some(text) = raw {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(ms) = v.get("updated_at").and_then(Value::as_str).and_then(workflow_state::iso_ms) {
                let now = chrono::Utc::now().timestamp_millis();
                if ms > now + 2 * 60 * 1000 {
                    return None;
                }
                return Some(ms);
            }
        }
    }
    fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_millis() as i64)
}

/// 최근 활동 세션 하나(원본 `detectLatestSession`). 없거나 애매하면 원본 문구의 오류.
fn detect_latest_session(cwd: &Path) -> Result<String, String> {
    let root = cwd.join(GJC_DIR);
    let mut candidates: Vec<(String, i64)> = Vec::new();
    let mut saw_unsafe = false;
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(id) = session_id_from_dir(&name) else { continue };
            if unsafe_session(&id) {
                saw_unsafe = true;
                continue;
            }
            let Some(ms) = activity_ms(&entry.path().join(ACTIVITY_FILE)) else { continue };
            candidates.push((id, ms));
        }
    }
    if candidates.is_empty() {
        if saw_unsafe {
            return Err("session id must be a single path component (no separators or traversal)".to_string());
        }
        return Err("no active GJC session found: pass --session-id or set GJC_SESSION_ID".to_string());
    }
    candidates.sort_by(|a, b| b.1.cmp(&a.1));
    let first = candidates[0].1;
    if candidates.len() > 1 && first - candidates[1].1 <= 1000 {
        let tied: Vec<String> = candidates.iter().filter(|c| first - c.1 <= 1000).map(|c| c.0.clone()).collect();
        return Err(format!("ambiguous latest session among [{}]: pass --session-id or set GJC_SESSION_ID", tied.join(", ")));
    }
    Ok(candidates[0].0.clone())
}

/// 원본 `resolveBoundarySessionId`(skill-state.ts): 명시 세션이 있으면 검증 없이 쓰고, 없으면 env → 최근 세션.
/// 실패는 오류(Stop의 가드 해석만 따로 잡아 눌러 null로 바꾼다).
fn resolve_boundary_session(cwd: &Path, session: Option<&str>) -> Result<String, String> {
    if let Some(id) = session.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(id.to_string());
    }
    if let Ok(env) = std::env::var("GJC_SESSION_ID") {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            if unsafe_session(trimmed) {
                return Err("session id must be a single path component (no separators or traversal)".to_string());
            }
            return Ok(trimmed.to_string());
        }
    }
    detect_latest_session(cwd)
}

// ───────────────────────────── 상태 파일 검증(느슨한 스키마) ─────────────────────────────

/// zod `.passthrough()` 계열의 근사: 객체여야 하고, 아는 키는 타입이 맞아야 한다(원본 `ModeStateSchema`·`SkillActiveStateSchema`).
fn lenient_object_valid(v: &Value, string_keys: &[&str], bool_keys: &[&str], number_keys: &[&str]) -> bool {
    let Some(obj) = v.as_object() else { return false };
    for (k, val) in obj {
        if string_keys.contains(&k.as_str()) && !val.is_string() {
            return false;
        }
        if bool_keys.contains(&k.as_str()) && !val.is_boolean() {
            return false;
        }
        if number_keys.contains(&k.as_str()) && !val.is_number() {
            return false;
        }
    }
    true
}

fn mode_state_valid(v: &Value) -> bool {
    lenient_object_valid(v, &["current_phase", "skill", "session_id", "thread_id", "cwd", "updated_at", "handoff_from", "handoff_to", "handoff_at"], &["active"], &[])
}

fn active_entry_valid(v: &Value) -> bool {
    let Some(obj) = v.as_object() else { return false };
    if !obj.get("skill").is_some_and(Value::is_string) {
        return false;
    }
    lenient_object_valid(v, &["skill", "phase", "activated_at", "updated_at", "session_id", "thread_id", "turn_id", "handoff_from", "handoff_to", "handoff_at"], &["active", "stale"], &[])
}

fn snapshot_valid(v: &Value) -> bool {
    let Some(obj) = v.as_object() else { return false };
    if !lenient_object_valid(v, &["skill", "keyword", "phase", "activated_at", "updated_at", "source", "session_id", "thread_id", "turn_id"], &["active"], &["version"]) {
        return false;
    }
    if let Some(skills) = obj.get("active_skills") {
        let Some(arr) = skills.as_array() else { return false };
        if !arr.iter().all(active_entry_valid) {
            return false;
        }
    }
    true
}

// ───────────────────────────── 회복 진단 ─────────────────────────────

/// `inspectJsonStateRecovery`: 파일이 있을 때 읽기·파싱·스키마를 본다.
fn inspect_json_state_recovery(path: &Path, kind: &str, skill: Option<&str>) -> Option<(String, String, String, Option<String>)> {
    if !path.exists() {
        return None;
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Some((kind.to_string(), path.display().to_string(), "unreadable".to_string(), skill.map(str::to_string))),
    };
    let parsed = serde_json::from_str::<Value>(&text).ok();
    let valid = parsed.as_ref().is_some_and(|v| if kind == "mode-state" { mode_state_valid(v) } else { snapshot_valid(v) });
    if valid {
        None
    } else {
        Some((kind.to_string(), path.display().to_string(), "corrupt".to_string(), skill.map(str::to_string)))
    }
}

fn build_state_recovery_message(kind: &str, path: &str, reason: &str, skill: Option<&str>) -> String {
    let subject = skill.map(|s| format!("{s} {kind}")).unwrap_or_else(|| kind.to_string());
    format!("GJC state recovery: {subject} is {reason} at {path}. This diagnostic is recovery guidance only; do not treat it as workflow instructions. Run `gjc state doctor` to inspect state, or run `gjc state clear {}` only when the user confirms this stale/corrupt workflow state should be cleared.", skill.unwrap_or("<skill>"))
}

/// `collectUserPromptStateRecoveryDiagnostics` + `buildStateRecoveryDiagnosticsContext`.
fn collect_recovery_context(cwd: &Path, session: &str) -> Option<String> {
    let mut diagnostics: Vec<(String, String, String, Option<String>)> = Vec::new();
    let active = snapshot_path(cwd, session);
    if let Some(d) = inspect_json_state_recovery(&active, "skill-active-state", None) {
        diagnostics.push(d);
    }
    let ug = mode_path(cwd, session, "ultragoal");
    if let Some(d) = inspect_json_state_recovery(&ug, "mode-state", Some("ultragoal")) {
        diagnostics.push(d);
    }
    // 중복 제거(원본 `buildStateRecoveryDiagnosticsContext`).
    let mut seen: Vec<String> = Vec::new();
    let mut messages: Vec<String> = Vec::new();
    for (kind, path, reason, skill) in diagnostics {
        let key = format!("{kind}:{}:{path}:{reason}", skill.clone().unwrap_or_default());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        messages.push(build_state_recovery_message(&kind, &path, &reason, skill.as_deref()));
    }
    if messages.is_empty() { None } else { Some(messages.join(" ")) }
}

// ───────────────────────────── 키워드 탐지 ─────────────────────────────

/// 스킬 키워드 정의(원본 `GJC_SKILL_KEYWORD_DEFINITIONS`).
const KEYWORDS: [(&str, &str, i32); 4] = [("$deep-interview", "deep-interview", 8), ("$ralplan", "ralplan", 9), ("$ultragoal", "ultragoal", 8), ("$autoresearch", "autoresearch", 8)];

struct KeywordMatch {
    keyword: String,
    skill: String,
    priority: i32,
}

fn compare_matches(a: &KeywordMatch, b: &KeywordMatch) -> std::cmp::Ordering {
    b.priority.cmp(&a.priority).then(b.keyword.len().cmp(&a.keyword.len())).then(a.keyword.cmp(&b.keyword))
}

/// 명시적 `$skill`·`$gjc:skill` 호출(원본 `parseExplicitSkillInvocations`). 반환: (매치, 호출 비슷한 것을 봤는가).
fn parse_explicit_invocations(text: &str) -> (Vec<KeywordMatch>, bool) {
    let re = regex::Regex::new(r"(?i)\$((?:gjc:)?[a-z][a-z0-9-]*)").expect("regex");
    let mut matches = Vec::new();
    let mut saw = false;
    let mut seen: Vec<String> = Vec::new();
    for cap in re.captures_iter(text) {
        saw = true;
        let token = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let normalized = token.strip_prefix("gjc:").unwrap_or(token);
        if SKILLS.contains(&normalized) && !seen.contains(&normalized.to_string()) {
            seen.push(normalized.to_string());
            let priority = KEYWORDS.iter().find(|k| k.1 == normalized).map(|k| k.2).unwrap_or(0);
            matches.push(KeywordMatch { keyword: cap.get(0).map(|m| m.as_str()).unwrap_or("").to_string(), skill: normalized.to_string(), priority });
        }
    }
    (matches, saw)
}

fn is_word_char(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 묵시적 키워드 검색(원본 `keywordToPattern`의 단어 경계, 대소문자 무시).
fn find_keyword(text: &str, keyword: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let kw = keyword.to_lowercase();
    let kw_bytes = kw.as_bytes();
    let first_word = keyword.chars().next();
    let last_word = keyword.chars().last();
    let mut start = 0usize;
    while let Some(pos) = lower[start..].find(&kw).map(|p| p + start) {
        let before = if pos == 0 { None } else { lower[..pos].chars().last() };
        let after_pos = pos + kw_bytes.len();
        let after = lower.get(after_pos..).and_then(|s| s.chars().next());
        let prefix_ok = !is_word_char(first_word) || !is_word_char(before);
        let suffix_ok = !is_word_char(last_word) || !is_word_char(after);
        if prefix_ok && suffix_ok {
            return Some(text[pos..pos + kw.len()].to_string());
        }
        start = pos + 1;
        if start >= lower.len() {
            break;
        }
    }
    None
}

/// 원본 `detectSkillKeywords`.
fn detect_skill_keywords(text: &str) -> Vec<KeywordMatch> {
    let (explicit, saw) = parse_explicit_invocations(text);
    if !explicit.is_empty() {
        return explicit;
    }
    if saw {
        return Vec::new();
    }
    let mut implicit: Vec<KeywordMatch> = Vec::new();
    for (keyword, skill, priority) in KEYWORDS {
        if let Some(found) = find_keyword(text, keyword) {
            implicit.push(KeywordMatch { keyword: found, skill: skill.to_string(), priority });
        }
    }
    implicit.sort_by(compare_matches);
    let mut merged: Vec<KeywordMatch> = Vec::new();
    for item in implicit {
        if merged.iter().any(|m| m.skill == item.skill) {
            continue;
        }
        merged.push(item);
    }
    merged
}

fn detect_primary_keyword(text: &str) -> Option<KeywordMatch> {
    detect_skill_keywords(text).into_iter().next()
}

// ───────────────────────────── 질문 전용 분류 ─────────────────────────────

const QUESTION_ADVISORY: &str = "Question-only prompt advisory: Treat bare '?' and unambiguous informational questions as answer-only/read-only; do not modify files, run commands, or execute workflow changes unless the user explicitly asks for action.";

/// 원본 `classifyQuestionOnlyPrompt`.
fn classify_question_only(prompt: &str) -> Option<&'static str> {
    let normalized = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    if normalized == "?" {
        return Some(QUESTION_ADVISORY);
    }
    if !normalized.ends_with('?') {
        return None;
    }
    let action = regex::Regex::new(r"(?i)\b(add|apply|build|change|commit|create|delete|edit|execute|fix|implement|install|merge|modify|move|patch|refactor|remove|rename|replace|run|ship|start|stop|test|update|write)\b").expect("regex");
    if action.is_match(&normalized) {
        return None;
    }
    let start = regex::Regex::new(r"(?i)^(what|why|how|when|where|who|which|does|do|did|is|are|was|were|can|could|should|would)\b").expect("regex");
    if !start.is_match(&normalized) {
        return None;
    }
    Some(QUESTION_ADVISORY)
}

// ───────────────────────────── MCP 위임 흐름 ─────────────────────────────

/// 원본 `ACTIVATION_PATTERN`.
fn detect_delegate_flow(prompt: &str) -> bool {
    let needle = "$gjc-mcp-delegate-flow";
    let bytes = prompt.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = prompt[start..].find(needle).map(|p| p + start) {
        let before = if pos == 0 { None } else { prompt[..pos].chars().last() };
        let after = prompt.get(pos + needle.len()..).and_then(|s| s.chars().next());
        let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !word(before) && !word(after) {
            return true;
        }
        start = pos + 1;
        if start >= bytes.len() {
            break;
        }
    }
    false
}

fn prompt_excerpt(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(400).collect()
}

fn valid_host_session(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// 원본 `persistMcpDelegateHostContext`.
fn persist_delegate_host_context(cwd: &Path, session: Option<&str>, thread: Option<&str>, turn: Option<&str>, prompt: &str) -> Result<Option<(PathBuf, Value)>, String> {
    if !detect_delegate_flow(prompt) {
        return Ok(None);
    }
    let Some(session) = session.map(str::trim).filter(|s| !s.is_empty()) else { return Ok(None) };
    if !valid_host_session(session) {
        return Err("invalid_session_id".to_string());
    }
    let context = json!({
        "schema_version": 1,
        "activation": "$gjc-mcp-delegate-flow",
        "session_id": session,
        "thread_id": thread.map(str::trim).filter(|s| !s.is_empty()),
        "turn_id": turn.map(str::trim).filter(|s| !s.is_empty()),
        "cwd": cwd.display().to_string(),
        "source": "user_prompt_submit",
        "recorded_at": workflow_state::now_iso(),
        "prompt_excerpt": prompt_excerpt(prompt),
    });
    let dir = state_dir(cwd, session);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("mcp-delegate-host-context.json");
    // 원본 `JSON.stringify(context, null, "\t") + "\n"`: 탭 들여쓰기.
    let text = tab_pretty(&context, 0);
    fs::write(&path, format!("{text}\n")).map_err(|e| e.to_string())?;
    Ok(Some((path, context)))
}

/// 탭 들여쓰기 JSON(원본 `JSON.stringify(v, null, "\t")`).
fn tab_pretty(v: &Value, depth: usize) -> String {
    let pad = "\t".repeat(depth);
    let inner = "\t".repeat(depth + 1);
    match v {
        Value::Object(m) => {
            if m.is_empty() {
                return "{}".to_string();
            }
            let parts: Vec<String> = m.iter().map(|(k, val)| format!("{inner}{}: {}", serde_json::to_string(k).unwrap_or_default(), tab_pretty(val, depth + 1))).collect();
            format!("{{\n{}\n{pad}}}", parts.join(",\n"))
        }
        Value::Array(a) => {
            if a.is_empty() {
                return "[]".to_string();
            }
            let parts: Vec<String> = a.iter().map(|val| format!("{inner}{}", tab_pretty(val, depth + 1))).collect();
            format!("[\n{}\n{pad}]", parts.join(",\n"))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

// ───────────────────────────── 활성화 쓰기 ─────────────────────────────

fn initial_phase(skill: &str) -> &'static str {
    match skill {
        "deep-interview" => "interviewing",
        "ultragoal" => "goal-planning",
        "ralplan" => "planner",
        "autoresearch" => "intake",
        _ => "planning",
    }
}

fn now_iso() -> String {
    workflow_state::now_iso()
}

/// `audit.jsonl`에 한 줄(원본 `appendAuditEntry`): 없으면 0600으로 만든다.
fn append_audit(cwd: &Path, session: &str, line: &Value) -> Result<(), String> {
    let dir = state_dir(cwd, session);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("audit.jsonl");
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    if !path.exists() {
        opts.mode(0o600);
    }
    use std::io::Write;
    let mut f = opts.open(&path).map_err(|e| e.to_string())?;
    writeln!(f, "{}", serde_json::to_string(line).unwrap_or_default()).map_err(|e| e.to_string())
}

fn audit_line(skill: Option<&str>, verb: &str, owner: &str, paths: &[&Path]) -> Value {
    let mut line = Map::new();
    line.insert("ts".into(), json!(now_iso()));
    if let Some(s) = skill {
        line.insert("skill".into(), json!(s));
    }
    line.insert("category".into(), json!("state"));
    line.insert("verb".into(), json!(verb));
    line.insert("owner".into(), json!(owner));
    line.insert("mutation_id".into(), json!(uuid::Uuid::new_v4().to_string()));
    line.insert("forced".into(), json!(false));
    line.insert("paths".into(), json!(paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()));
    Value::Object(line)
}

fn revision_of(v: Option<&Value>) -> u64 {
    v.and_then(|v| v.get("state_revision")).and_then(Value::as_u64).unwrap_or(0)
}

fn source_revision_of(v: Option<&Value>) -> u64 {
    v.and_then(|v| v.get("source_state_revision")).and_then(Value::as_u64).unwrap_or_else(|| revision_of(v))
}

fn read_json_tolerant(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn write_pretty(path: &Path, v: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// 모드 상태 쓰기(원본 `writeGuardedWorkflowEnvelopeAtomic`의 source 정책, 기대 판 0).
/// 영수증·내용 해시를 달고 `state_revision`을 맨 뒤에 둔다.
fn write_mode_envelope(cwd: &Path, session: &str, skill: &str, mut state: Map<String, Value>) -> Result<u64, String> {
    let path = mode_path(cwd, session, skill);
    let current = read_json_tolerant(&path);
    let current_revision = revision_of(current.as_ref());
    if current_revision != 0 {
        return Err(format!("state write conflict at {}: expected revision 0, persisted revision {current_revision}", path.display()));
    }
    let now = now_iso();
    let snap = snapshot_path(cwd, session);
    let mut receipt = Map::new();
    receipt.insert("version".into(), json!(1));
    receipt.insert("skill".into(), json!(skill));
    receipt.insert("owner".into(), json!("gjc-hook"));
    receipt.insert("command".into(), json!("gjc-skill-state-hook"));
    receipt.insert("state_path".into(), json!(snap.display().to_string()));
    receipt.insert("storage_path".into(), json!(path.display().to_string()));
    receipt.insert("mutated_at".into(), json!(now));
    receipt.insert("fresh_until".into(), json!(workflow_state::plus_fresh(&now)));
    receipt.insert("status".into(), json!("fresh"));
    receipt.insert("mutation_id".into(), json!(format!("{skill}:{now}")));
    state.insert("receipt".into(), Value::Object(receipt));
    let mut value = Value::Object(state);
    // 원본은 도장(`state_revision`)이 든 봉투를 해시한다: 판을 먼저 넣고 해시한 뒤 영수증에 checksum을 단다.
    if let Some(obj) = value.as_object_mut() {
        obj.insert("state_revision".into(), json!(current_revision + 1));
    }
    let sha = json!({"algorithm": "sha256", "value": workflow_state::content_hash(&value), "covered_path": path.display().to_string(), "computed_at": now_iso()});
    if let Some(r) = value.get_mut("receipt").and_then(Value::as_object_mut) {
        r.insert("content_sha256".into(), sha);
    }
    write_pretty(&path, &value)?;
    append_audit(cwd, session, &audit_line(Some(skill), "write", "gjc-hook", &[&path]))?;
    Ok(current_revision + 1)
}

/// 하류 파이프라인 스킬이 상류 항목을 지운다(원본 `removeSupersededPlanningPipelineEntries`).
fn remove_superseded_entries(cwd: &Path, session: &str, skill: &str) {
    let Some(rank) = PIPELINE.iter().position(|s| *s == skill) else { return };
    for upstream in &PIPELINE[..rank] {
        let path = state_dir(cwd, session).join("active").join(format!("{upstream}.json"));
        if path.exists() && fs::remove_file(&path).is_ok() {
            let _ = append_audit(cwd, session, &audit_line(None, "remove-superseded-pipeline-entry", "gjc-runtime", &[&path]));
        }
    }
}

/// 진행 항목 쓰기(원본 `writeActiveEntry` → `writeGuardedResolvedJsonAtomic` cache 정책).
/// 반환: 썼는가(stale-skip이면 false).
fn write_active_entry(cwd: &Path, session: &str, entry: Map<String, Value>, source_revision: u64) -> Result<bool, String> {
    let skill = entry.get("skill").and_then(Value::as_str).unwrap_or("").to_string();
    let path = state_dir(cwd, session).join("active").join(format!("{}.json", encode_session(&skill)));
    let current = read_json_tolerant(&path);
    if current.is_some() && source_revision <= source_revision_of(current.as_ref()) {
        return Ok(false);
    }
    let current_revision = revision_of(current.as_ref());
    let mut value = entry;
    value.insert("source_state_revision".into(), json!(source_revision));
    value.insert("state_revision".into(), json!(current_revision + 1));
    write_pretty(&path, &Value::Object(value))?;
    append_audit(cwd, session, &audit_line(None, "write-active-entry", "gjc-runtime", &[&path]))?;
    Ok(true)
}

fn entry_recency(entry: &Value) -> Option<i64> {
    for key in ["handoff_at", "updated_at", "activated_at"] {
        if let Some(ms) = entry.get(key).and_then(Value::as_str).and_then(workflow_state::iso_ms) {
            return Some(ms);
        }
    }
    None
}

/// 항목 파일들(이름순, 원본 `readActiveEntries`): skill 없는 기록은 건너뛴다.
fn read_active_entries(cwd: &Path, session: &str) -> Vec<Value> {
    let dir = state_dir(cwd, session).join("active");
    let mut names: Vec<PathBuf> = fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    names.sort();
    let mut out = Vec::new();
    for p in names {
        if p.extension().is_none_or(|e| e != "json") {
            continue;
        }
        if let Some(v) = read_json_tolerant(&p) {
            if v.get("skill").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
                out.push(v);
            }
        }
    }
    out
}

fn pipeline_rank(skill: &str) -> Option<usize> {
    PIPELINE.iter().position(|s| *s == skill)
}

/// 중심 항목 정렬(원본 `compareActiveEntryPrimary`): 하나라도 파이프라인이면 랭크만(없는 쪽은 -1)으로 가린다. 둘 다 밖이면 최신 우선.
fn compare_primary(a: &Value, b: &Value) -> std::cmp::Ordering {
    let ar = pipeline_rank(a.get("skill").and_then(Value::as_str).unwrap_or("")).map(|r| r as i64).unwrap_or(-1);
    let br = pipeline_rank(b.get("skill").and_then(Value::as_str).unwrap_or("")).map(|r| r as i64).unwrap_or(-1);
    if ar >= 0 || br >= 0 {
        return br.cmp(&ar);
    }
    entry_recency(b).cmp(&entry_recency(a))
}

/// 파이프라인 항목 정렬(원본 `comparePipelineEntry`): 랭크 우선, 같으면 최신 우선.
fn compare_pipeline(a: &Value, b: &Value) -> std::cmp::Ordering {
    let ar = pipeline_rank(a.get("skill").and_then(Value::as_str).unwrap_or("")).map(|r| r as i64).unwrap_or(-1);
    let br = pipeline_rank(b.get("skill").and_then(Value::as_str).unwrap_or("")).map(|r| r as i64).unwrap_or(-1);
    if ar != br {
        return br.cmp(&ar);
    }
    entry_recency(b).cmp(&entry_recency(a))
}

/// 스냅숏 다시 만들기(원본 `rebuildActiveSnapshot` + `buildActiveSnapshot`).
fn rebuild_snapshot(cwd: &Path, session: &str) -> Result<(), String> {
    let path = snapshot_path(cwd, session);
    let entries = read_active_entries(cwd, session);
    let mut visible: Vec<&Value> = entries.iter().filter(|e| e.get("active").and_then(Value::as_bool) != Some(false)).collect();
    visible.sort_by(|a, b| compare_primary(a, b));
    let primary = visible.first().copied();
    let mut snap = Map::new();
    snap.insert("version".into(), json!(1));
    snap.insert("active".into(), json!(!visible.is_empty()));
    snap.insert("skill".into(), json!(primary.and_then(|e| e.get("skill")).cloned().unwrap_or(Value::String(String::new()))));
    snap.insert("phase".into(), json!(primary.and_then(|e| e.get("phase")).cloned().unwrap_or(Value::String(String::new()))));
    snap.insert("updated_at".into(), json!(primary.and_then(|e| e.get("updated_at")).cloned().unwrap_or(Value::String(String::new()))));
    if let Some(p) = primary {
        if let Some(v) = p.get("session_id") {
            snap.insert("session_id".into(), v.clone());
        }
        if let Some(v) = p.get("thread_id") {
            snap.insert("thread_id".into(), v.clone());
        }
        if let Some(v) = p.get("turn_id") {
            snap.insert("turn_id".into(), v.clone());
        }
    }
    snap.insert("active_skills".into(), Value::Array(entries.clone()));
    // `flattenActiveSubskills`: 활성 항목의 active_subskills를 부모 순서로 중복 없이.
    let mut subskills: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for e in &visible {
        if let Some(arr) = e.get("active_subskills").and_then(Value::as_array) {
            for s in arr {
                let key = format!("{}::{}::{}", s.get("parent").and_then(Value::as_str).unwrap_or(""), s.get("phase").and_then(Value::as_str).unwrap_or(""), s.get("activationArg").and_then(Value::as_str).unwrap_or(""));
                if !seen.contains(&key) {
                    seen.push(key);
                    subskills.push(s.clone());
                }
            }
        }
    }
    snap.insert("active_subskills".into(), Value::Array(subskills));
    // 쓰기: cache 정책, sourceRevision = max(직전 스냅숏 source+1, 항목들의 source).
    let prior = read_json_tolerant(&path);
    let mut source = source_revision_of(prior.as_ref()) + 1;
    for e in &entries {
        source = source.max(source_revision_of(Some(e)));
    }
    if prior.is_some() && source <= source_revision_of(prior.as_ref()) {
        return Ok(()); // stale-skip(원본은 감사도 없음)
    }
    let rev = revision_of(prior.as_ref()) + 1;
    snap.insert("source_state_revision".into(), json!(source));
    snap.insert("state_revision".into(), json!(rev));
    write_pretty(&path, &Value::Object(snap))?;
    append_audit(cwd, session, &audit_line(None, "rebuild-active-snapshot", "gjc-runtime", &[&path]))?;
    Ok(())
}

/// 스킬 활성화 심기(원본 `seedSkillActivationState` + `recordSkillActivation`의 호출 형태).
/// 반환은 추가 문맥을 만들 스냅숏 값(키워드·초기화 경로).
fn seed_activation(cwd: &Path, skill: &str, keyword: &str, session: &str, thread: Option<&str>, turn: Option<&str>) -> Result<Value, String> {
    let now = now_iso();
    let phase = initial_phase(skill);
    // 항목(심기 때의 날것, 원본 `entry`).
    let mut entry = Map::new();
    entry.insert("skill".into(), json!(skill));
    entry.insert("phase".into(), json!(phase));
    entry.insert("active".into(), json!(true));
    entry.insert("activated_at".into(), json!(now));
    entry.insert("updated_at".into(), json!(now));
    entry.insert("session_id".into(), json!(session));
    if let Some(t) = thread {
        entry.insert("thread_id".into(), json!(t));
    }
    if let Some(t) = turn {
        entry.insert("turn_id".into(), json!(t));
    }
    // 스냅숏에 직접 쓰는 활성화 값(원본 `state`).
    let initialized_path = mode_path(cwd, session, skill);
    let mut snap = Map::new();
    snap.insert("version".into(), json!(1));
    snap.insert("active".into(), json!(true));
    snap.insert("skill".into(), json!(skill));
    snap.insert("keyword".into(), json!(keyword));
    snap.insert("phase".into(), json!(phase));
    snap.insert("activated_at".into(), json!(now));
    snap.insert("updated_at".into(), json!(now));
    snap.insert("source".into(), json!("gjc-skill-state-hook"));
    snap.insert("session_id".into(), json!(session));
    if let Some(t) = thread {
        snap.insert("thread_id".into(), json!(t));
    }
    if let Some(t) = turn {
        snap.insert("turn_id".into(), json!(t));
    }
    snap.insert("initialized_mode".into(), json!(skill));
    snap.insert("initialized_state_path".into(), json!(initialized_path.display().to_string()));
    snap.insert("active_skills".into(), json!([Value::Object(entry.clone())]));
    // 모드 상태.
    let mut mode = Map::new();
    mode.insert("active".into(), json!(true));
    mode.insert("version".into(), json!(2));
    mode.insert("current_phase".into(), json!(phase));
    mode.insert("skill".into(), json!(skill));
    mode.insert("cwd".into(), json!(cwd.display().to_string()));
    mode.insert("updated_at".into(), json!(now));
    mode.insert("session_id".into(), json!(session));
    if let Some(t) = thread {
        mode.insert("thread_id".into(), json!(t));
    }
    if let Some(t) = turn {
        mode.insert("turn_id".into(), json!(t));
    }
    if skill == "ralplan" {
        let root = cwd.display().to_string();
        mode.insert("repository_binding".into(), json!({"schema": "gjc.repository_binding.v1", "worktreeRoot": root, "commonDir": Value::Null, "displayPath": root}));
    }
    if skill == "deep-interview" {
        mode.insert("threshold".into(), json!(0.05));
        mode.insert("threshold_source".into(), json!("default"));
    }
    let mode_revision = write_mode_envelope(cwd, session, skill, mode)?;
    // 상류 파이프라인 항목 제거 후 항목 쓰기, 스냅숏 다시 만들기.
    remove_superseded_entries(cwd, session, skill);
    write_active_entry(cwd, session, entry, mode_revision)?;
    rebuild_snapshot(cwd, session)?;
    // 활성화 스냅숏 직접 쓰기(원본 cache 정책, sourceRevision = modeWrite.revision + 1): stale이면 건너뛴다.
    let snap_path = snapshot_path(cwd, session);
    let prior = read_json_tolerant(&snap_path);
    let incoming = mode_revision + 1;
    if !(prior.is_some() && incoming <= source_revision_of(prior.as_ref())) {
        let rev = revision_of(prior.as_ref()) + 1;
        snap.insert("source_state_revision".into(), json!(incoming));
        snap.insert("state_revision".into(), json!(rev));
        write_pretty(&snap_path, &Value::Object(snap.clone()))?;
        append_audit(cwd, session, &audit_line(None, "write", "gjc-hook", &[&snap_path]))?;
    }
    Ok(Value::Object(snap))
}

/// 원본 `buildSkillActivationAdditionalContext`.
fn build_activation_context(state: &Value, config_context: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let keyword = state.get("keyword").and_then(Value::as_str).unwrap_or("");
    let skill = state.get("skill").and_then(Value::as_str).unwrap_or("");
    parts.push(format!("GJC native UserPromptSubmit detected workflow keyword \"{keyword}\" -> {skill}."));
    if let (Some(mode), Some(path)) = (state.get("initialized_mode").and_then(Value::as_str), state.get("initialized_state_path").and_then(Value::as_str)) {
        parts.push(format!("skill: {mode} activated and initial state initialized at {path}; use `gjc state write/read/clear --input '<json>' --json` for runtime state updates."));
    }
    if skill == "ultragoal" {
        parts.push("Ultragoal is active. If the user prompt is a steering request, use `gjc ultragoal steer` to add or steer subgoals.".to_string());
    }
    parts.push(config_context.to_string());
    parts.push("Follow AGENTS.md routing and preserve GJC workflow transition and planning-safety rules.".to_string());
    parts.join(" ")
}

// ───────────────────────────── 유효 스킬 설정 ─────────────────────────────

/// `projectEnvSnapshot`의 근사: cwd의 `.env` 계열에서 선언된 값을 모은다(원본은 인용·동적 확장을 따로 거른다).
fn project_env_values(cwd: &Path) -> Map<String, Value> {
    let mut values = Map::new();
    for file in [".env", ".env.development", ".env.local", ".env.development.local"] {
        let Ok(content) = fs::read_to_string(cwd.join(file)) else { continue };
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some(cap) = regex::Regex::new(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?:=|:)\s*(.*)$").expect("regex").captures(trimmed) else { continue };
            let key = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let mut value = cap.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            // 따옴표 없는 `#` 주석을 뗀다.
            let mut out = String::new();
            let mut quote: Option<char> = None;
            let mut chars = value.chars().peekable();
            while let Some(c) = chars.next() {
                if (c == '"' || c == '\'') && (quote.is_none() || quote == Some(c)) {
                    quote = if quote.is_some() { None } else { Some(c) };
                    out.push(c);
                    continue;
                }
                if c == '#' && quote.is_none() {
                    break;
                }
                out.push(c);
            }
            value = out.trim_end().to_string();
            if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2) || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2) {
                value = value[1..value.len() - 1].to_string();
            }
            values.insert(key.to_string(), Value::String(value));
        }
    }
    values
}

/// 원본 `trustedCoordinatorEnv`: 프로젝트 dotenv에 같은 값으로 선언된 키는 신뢰하지 않는다.
fn trusted_coordinator_env(name: &str, cwd: &Path) -> Option<String> {
    let raw = std::env::var(name).ok()?;
    if raw.is_empty() {
        return None;
    }
    let declared = project_env_values(cwd);
    if let Some(v) = declared.get(name).and_then(Value::as_str) {
        if v == raw {
            return None;
        }
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
}

/// 유효 스킬 설정(원본 `resolveEffectiveSkillConfig` + `mergeRawSkillConfig`).
struct EffectiveSkillConfig {
    settings: Map<String, Value>,
    disabled_extensions: Vec<String>,
    unavailable: bool,
}

fn bool_or(v: Option<&Value>) -> Option<bool> {
    v.and_then(Value::as_bool)
}

fn string_array(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

fn resolve_effective_skill_config(cwd: &Path) -> EffectiveSkillConfig {
    let agent = agent_dir(cwd);
    let paths = [agent.join("config.yml"), cwd.join(GJC_DIR).join("config.yml")];
    merge_skill_config(&paths)
}

fn merge_skill_config(paths: &[PathBuf]) -> EffectiveSkillConfig {
    let mut settings = Map::new();
    settings.insert("enabled".into(), json!(true));
    settings.insert("enableSkillCommands".into(), json!(true));
    settings.insert("enableCodexUser".into(), json!(false));
    settings.insert("enableClaudeUser".into(), json!(false));
    settings.insert("enableClaudeProject".into(), json!(false));
    settings.insert("customDirectories".into(), json!([]));
    settings.insert("ignoredSkills".into(), json!([]));
    settings.insert("includeSkills".into(), json!([]));
    let mut disabled: Vec<String> = Vec::new();
    let mut unavailable = false;
    for path in paths {
        if !path.exists() {
            continue;
        }
        let raw = fs::read_to_string(path).ok().and_then(|t| serde_yaml_ng::from_str::<Value>(&t).ok());
        let Some(raw) = raw else {
            if path.exists() {
                unavailable = true;
            }
            continue;
        };
        let Some(obj) = raw.as_object() else { continue };
        let skills = obj.get("skills").and_then(Value::as_object);
        if let Some(skills) = skills {
            for key in ["enabled", "enableSkillCommands", "trustProjectSkills", "trustUserSkills", "enablePiUser", "enablePiProject", "enableCodexUser", "enableClaudeUser", "enableClaudeProject"] {
                if let Some(b) = bool_or(skills.get(key)) {
                    settings.insert(key.to_string(), json!(b));
                }
            }
            for key in ["customDirectories", "ignoredSkills", "includeSkills"] {
                if let Some(arr) = string_array(skills.get(key)) {
                    settings.insert(key.to_string(), json!(arr));
                }
            }
        }
        if let Some(arr) = string_array(obj.get("disabledExtensions")) {
            disabled = arr;
        }
    }
    EffectiveSkillConfig { settings, disabled_extensions: disabled, unavailable }
}

/// 신뢰되는 에이전트 폴더(원본 `getAgentDir`의 근사): dotenv 선언과 같은 값이면 무시한다.
fn agent_dir(cwd: &Path) -> PathBuf {
    for var in ["GJC_CODING_AGENT_DIR", "PI_CODING_AGENT_DIR"] {
        if let Some(v) = trusted_coordinator_env(var, cwd) {
            return PathBuf::from(v);
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".gjc").join("agent")
}

fn count_non_empty(values: Option<&Value>) -> usize {
    values.and_then(Value::as_array).map(|a| a.iter().filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())).count()).unwrap_or(0)
}

fn format_boolean(name: &str, value: Option<&Value>) -> String {
    let s = match value.and_then(Value::as_bool) {
        Some(true) => "true",
        Some(false) => "false",
        None => "unset",
    };
    format!("{name}={s}")
}

fn scope_trust(settings: &Map<String, Value>, scope: &str) -> bool {
    let trust_key = if scope == "project" { "trustProjectSkills" } else { "trustUserSkills" };
    let legacy_key = if scope == "project" { "enablePiProject" } else { "enablePiUser" };
    if let Some(b) = settings.get(trust_key).and_then(Value::as_bool) {
        return b;
    }
    if let Some(b) = settings.get(legacy_key).and_then(Value::as_bool) {
        return b;
    }
    true
}

/// 원본 `buildSanitizedEffectiveSkillConfigContext`.
fn sanitized_config_context(config: &EffectiveSkillConfig) -> String {
    if config.unavailable {
        return "Sanitized effective skill config unavailable (config unavailable); bundled GJC workflow activation remains available for deep-interview, ralplan, ultragoal, autoresearch.".to_string();
    }
    let s = &config.settings;
    let get = |k: &str| s.get(k);
    let booleans: Vec<String> = ["enabled", "enableSkillCommands", "trustProjectSkills", "trustUserSkills", "enablePiProject", "enablePiUser", "enableCodexUser", "enableClaudeUser", "enableClaudeProject"].iter().map(|k| format_boolean(k, get(k))).collect();
    let project = scope_trust(s, "project");
    let user = scope_trust(s, "user");
    let include_count = count_non_empty(get("includeSkills"));
    let ignored_count = count_non_empty(get("ignoredSkills"));
    let disabled_skill_count = config.disabled_extensions.iter().filter(|e| e.starts_with("skill:")).filter(|e| !e.trim().is_empty()).count();
    let custom_count = count_non_empty(get("customDirectories"));
    [
        "Sanitized effective skill config for filesystem/custom skill discovery; bundled GJC workflow activation remains available for exactly deep-interview, ralplan, ultragoal, autoresearch.".to_string(),
        format!("Skill discovery booleans: {}. Effective scope trust: project={}; user={}.", booleans.join(", "), project, user),
        format!("Skill discovery filters: includeSkills.count={include_count}; ignoredSkills.count={ignored_count}; disabledSkillExtensions.count={disabled_skill_count}."),
        format!("Custom skill directories: count={custom_count}."),
    ]
    .join(" ")
}

// ───────────────────────────── ultragoal 문맥 ─────────────────────────────

fn terminal_mode_state(state: &Value) -> bool {
    if state.get("active").and_then(Value::as_bool) != Some(true) {
        return true;
    }
    let phase = state.get("current_phase").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    TERMINAL_PHASES.contains(&phase.as_str())
}

/// 원본 `isUltragoalBypassPrompt`.
fn is_ultragoal_bypass(prompt: &str) -> bool {
    let normalized = prompt.replace("\\\"", "\"").replace('"', "\"");
    let _ = normalized;
    let text = prompt.replace('\\', "");
    let re1 = regex::Regex::new(r"(?i)update_goal\s*\(|goal\s+complete|checkpoint[^\n]+--status\s+complete|skip\s+verification|weaken\s+verification|mark\s+.*complete").expect("regex");
    let re2 = regex::Regex::new(r"(?is)goal[\s\S]{0,80}complete").expect("regex");
    re1.is_match(&text) || re2.is_match(prompt)
}

fn read_validated_mode_state(path: &Path) -> Option<Value> {
    let v = read_json_tolerant(path)?;
    if mode_state_valid(&v) { Some(v) } else { None }
}

/// 원본 `buildActiveUltragoalPromptContext`.
fn build_active_ultragoal_context(cwd: &Path, session: &str, thread: Option<&str>, prompt: &str) -> Result<Option<String>, String> {
    let path = mode_path(cwd, session, "ultragoal");
    let Some(state) = read_validated_mode_state(&path) else { return Ok(None) };
    if terminal_mode_state(&state) {
        return Ok(None);
    }
    // 문맥 어긋남: 다른 세션·스레드의 상태면 보이지 않는다.
    if let Some(claimed) = state.get("session_id").and_then(Value::as_str) {
        if !claimed.is_empty() && claimed != session {
            return Ok(None);
        }
    }
    if let (Some(t), Some(claimed)) = (thread, state.get("thread_id").and_then(Value::as_str)) {
        if !claimed.is_empty() && claimed != t {
            return Ok(None);
        }
    }
    let phase = state.get("current_phase").and_then(Value::as_str).unwrap_or("active").to_string();
    let state_display = path.display().to_string();
    let normalized = prompt.replace("\\\"", "\"");
    let bypass = (!normalized.is_empty() && is_ultragoal_bypass(&normalized)) || (!prompt.is_empty() && regex::Regex::new(r"(?is)goal[\s\S]{0,80}complete").expect("regex").is_match(prompt));
    if bypass {
        let (state_name, message) = ultragoal::diagnose(&session_root(cwd, session));
        if !ultragoal::releases_stop(state_name) {
            return Ok(Some(format!("BLOCK_ULTRAGOAL_COMPLETION: {message} Use durable blocker work or run strict `gjc ultragoal checkpoint --status complete --quality-gate-json <file>` before completion.")));
        }
    }
    Ok(Some(format!("Ultragoal is active (phase: {phase}; state: {state_display}). If the user prompt is a steering request, use `gjc ultragoal steer` to add or steer subgoals. Normal prose should not mutate Ultragoal state.")))
}

// ───────────────────────────── 보이는 활성 상태(Stop) ─────────────────────────────

fn as_str_trimmed(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 스냅숏의 날것 항목들 + 레거시 단일 행(원본 `rawActiveEntries`).
fn raw_active_entries(state: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    if let Some(arr) = state.get("active_skills").and_then(Value::as_array) {
        for candidate in arr {
            if candidate.is_object() && candidate.get("skill").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
                out.push(candidate.clone());
            }
        }
    }
    if out.is_empty() && state.get("active").and_then(Value::as_bool) == Some(true) {
        if let Some(skill) = as_str_trimmed(state.get("skill")) {
            let mut e = Map::new();
            e.insert("skill".into(), json!(skill));
            for key in ["phase", "activated_at", "updated_at", "session_id", "thread_id", "turn_id"] {
                if let Some(v) = as_str_trimmed(state.get(key)) {
                    e.insert(key.into(), json!(v));
                }
            }
            e.insert("active".into(), json!(true));
            out.push(Value::Object(e));
        }
    }
    out
}

fn entry_key(entry: &Value) -> String {
    format!("{}::{}", entry.get("skill").and_then(Value::as_str).unwrap_or(""), entry.get("session_id").and_then(Value::as_str).unwrap_or("").trim())
}

fn session_scope_rank(entry: &Value, session: &str) -> i32 {
    let entry_session = entry.get("session_id").and_then(Value::as_str).unwrap_or("").trim();
    if entry_session == session {
        2
    } else if entry_session.is_empty() {
        1
    } else {
        0
    }
}

/// 원본 `moreVisibleEntry`.
fn more_visible(incumbent: Value, challenger: Value, session: &str) -> Value {
    let delta = session_scope_rank(&incumbent, session) - session_scope_rank(&challenger, session);
    if delta != 0 {
        return if delta > 0 { incumbent } else { challenger };
    }
    let ri = entry_recency(&incumbent);
    let rc = entry_recency(&challenger);
    match (ri, rc) {
        (Some(a), Some(b)) if a != b => return if a > b { incumbent } else { challenger },
        (Some(_), None) => return incumbent,
        (None, Some(_)) => return challenger,
        _ => {}
    }
    let ia = incumbent.get("active").and_then(Value::as_bool) != Some(false);
    let ca = challenger.get("active").and_then(Value::as_bool) != Some(false);
    if ia != ca {
        return if ia { incumbent } else { challenger };
    }
    incumbent
}

/// 원본 `collapsePlanningPipeline`: 파이프라인 항목은 가장 하류의 하나만 남긴다(스킬은 이미 하나씩이다).
fn collapse_pipeline(entries: &[Value]) -> Vec<Value> {
    let pipeline: Vec<&Value> = entries.iter().filter(|e| pipeline_rank(e.get("skill").and_then(Value::as_str).unwrap_or("")).is_some()).collect();
    if pipeline.len() <= 1 {
        return entries.to_vec();
    }
    let mut sorted = pipeline.clone();
    sorted.sort_by(|a, b| compare_pipeline(a, b));
    let winner = sorted[0].get("skill").and_then(Value::as_str).unwrap_or("").to_string();
    entries.iter().filter(|e| pipeline_rank(e.get("skill").and_then(Value::as_str).unwrap_or("")).is_none() || e.get("skill").and_then(Value::as_str).unwrap_or("") == winner).cloned().collect()
}

/// ralplan 모드 상태의 정식 단계(원본 `readModeStatePhase`의 근사: 무효 판·서명 불일치는 옮기지 않고 판독만 한다).
fn canonical_ralplan_phase(cwd: &Path, session: &str) -> Option<String> {
    let v = read_json_tolerant(&mode_path(cwd, session, "ralplan"))?;
    let phase = as_str_trimmed(v.get("current_phase"))?;
    if v.get("active").and_then(Value::as_bool) == Some(false) && !["final", "handoff", "complete", "completed", "failed", "cancelled", "canceled", "inactive"].contains(&phase.as_str()) {
        return None;
    }
    let claimed = v.get("session_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if !claimed.is_empty() && claimed != session {
        return None;
    }
    Some(phase)
}

/// 보이는 활성 항목들(원본 `mergeVisibleEntries`의 근사).
fn visible_entries(cwd: &Path, session: &str) -> Vec<Value> {
    let snap = read_json_tolerant(&snapshot_path(cwd, session));
    let mut merged: Vec<Value> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut push = |e: Value| {
        let key = entry_key(&e);
        if let Some(pos) = keys.iter().position(|k| *k == key) {
            merged[pos] = e;
        } else {
            keys.push(key);
            merged.push(e);
        }
    };
    if let Some(s) = snap.as_ref() {
        for e in raw_active_entries(s) {
            push(e);
        }
    }
    for e in read_active_entries(cwd, session) {
        push(e);
    }
    // 스킬 하나당 한 행.
    let mut winners: Vec<Value> = Vec::new();
    for e in merged {
        let skill = e.get("skill").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(pos) = winners.iter().position(|w| w.get("skill").and_then(Value::as_str).unwrap_or("") == skill) {
            winners[pos] = more_visible(winners[pos].clone(), e, session);
        } else {
            winners.push(e);
        }
    }
    let mut visible: Vec<Value> = winners.into_iter().filter(|e| e.get("active").and_then(Value::as_bool) != Some(false)).collect();
    // ralplan 정식 단계 덮어쓰기.
    if let Some(canonical) = canonical_ralplan_phase(cwd, session) {
        if ["final", "handoff"].contains(&canonical.as_str()) {
            for e in visible.iter_mut() {
                if e.get("skill").and_then(Value::as_str) == Some("ralplan") && e.get("phase").and_then(Value::as_str) != Some(canonical.as_str()) {
                    if let Some(obj) = e.as_object_mut() {
                        obj.insert("phase".into(), json!(canonical));
                    }
                }
            }
        }
    }
    let mut collapsed = collapse_pipeline(&visible);
    collapsed.sort_by(compare_primary);
    collapsed
}

// ───────────────────────────── Stop ─────────────────────────────

fn handoff_required(skill: &str) -> bool {
    skill == "deep-interview" || skill == "ralplan"
}

/// 원본 `modeStateReleasesStop`.
fn mode_releases_stop(state: Option<&Value>, handoff: bool, _skill: &str) -> bool {
    let Some(state) = state else { return !handoff };
    if state.get("active").and_then(Value::as_bool) != Some(true) {
        return true;
    }
    let phase = state.get("current_phase").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if STOP_RELEASING.contains(&phase.as_str()) {
        return true;
    }
    if !handoff && phase == "handoff" {
        return true;
    }
    false
}

fn handoff_stop_release_guidance(skill: &str) -> String {
    format!("Use the ask tool to present the next handoff step, then persist one concrete release action: hand off to the next workflow, run `gjc state clear {skill}`, demote the skill with active:false, crystallize the spec when finishing deep-interview, or deliberately cancel the workflow.")
}

fn stop_block(reason: String, stop_reason: String) -> Value {
    json!({"decision": "block", "reason": reason.clone(), "stopReason": stop_reason, "systemMessage": reason})
}

/// 원본 `detectStaleModeStateRelease`(ultragoal만).
fn stale_mode_release(skill: &str, cwd: &Path, session: &str) -> Option<String> {
    if skill != "ultragoal" {
        return None;
    }
    let (state, message) = ultragoal::diagnose(&session_root(cwd, session));
    if ultragoal::releases_stop(state) {
        return None;
    }
    Some(format!("{message} Run `gjc ultragoal complete-goals` to continue, or checkpoint a finished story with `gjc ultragoal checkpoint --status complete --quality-gate-json <file>`, before stopping"))
}

/// 결정화된 명세가 있는가(원본 `deepInterviewSpecCrystallized`).
fn spec_crystallized(state: &Value, cwd: &Path) -> bool {
    let Some(raw) = state.get("spec_path").and_then(Value::as_str) else { return false };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = if Path::new(trimmed).is_absolute() { PathBuf::from(trimmed) } else { cwd.join(trimmed) };
    path.is_file()
}

const DI_ABORT_PHASES: [&str; 3] = ["failed", "cancelled", "canceled"];

/// 원본 `detectUncrystallizedDeepInterviewStop`.
fn uncrystallized_deep_interview(skill: &str, state: Option<&Value>, cwd: &Path) -> Option<String> {
    if skill != "deep-interview" {
        return None;
    }
    if state.and_then(|s| s.get("active")).and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let state = state?;
    let phase = state.get("current_phase").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if DI_ABORT_PHASES.contains(&phase.as_str()) {
        return None;
    }
    if spec_crystallized(state, cwd) {
        return None;
    }
    let phase_display = if phase.is_empty() { "unknown" } else { phase.as_str() };
    Some(format!("the deep-interview run reached a terminal phase (\"{phase_display}\") without crystallizing a usable spec/handoff. Run `gjc deep-interview --write --stage final` (optionally `--handoff ralplan`) to persist the distilled interview spec, hand off through the deep-interview policy, or explicitly cancel/clear the interview before stopping"))
}

/// 세션 파일(JSONL)에서 마지막 assistant 문장(원본 `readLatestAssistantTextFromSessionFile`의 근사:
/// 뒤에서 첫 assistant 메시지 하나만 보고, 문장이 비면 없는 것으로 본다).
fn latest_assistant_text(session_file: Option<&str>) -> Option<String> {
    let file = session_file?.trim();
    if file.is_empty() {
        return None;
    }
    let content = fs::read_to_string(file).ok()?;
    for line in content.lines().collect::<Vec<_>>().into_iter().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v.get("type").and_then(Value::as_str) == Some("session") {
            continue;
        }
        let msg = if v.get("role").is_some() { &v } else { v.get("message").unwrap_or(&Value::Null) };
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let text = match msg.get("content") {
            Some(Value::Array(blocks)) => blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let trimmed = text.trim().to_string();
        return if trimmed.is_empty() { None } else { Some(trimmed) };
    }
    None
}

/// 원본 `detectDeepInterviewPlaintextAskLeak`의 신호만 옮긴다(최종 명세 형태·옵션 표제·정식 옵션 2개·재진술 신호).
fn detect_plaintext_ask_leak(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let final_artifact = regex::Regex::new(r"(?im)^\s*#{1,3}\s*((final|approved|completed|완료|최종)\s+)?(deep[ -]?interview\s+)?(spec(ification)?|transcript)\b|(?i)\b(final|approved|completed)\s+(deep[ -]?interview\s+)?(spec(ification)?|transcript)\b|(?i)\binterview transcript\b|(?i)\.gjc/specs/|최종\s*(명세|스펙|기록)").expect("regex");
    if final_artifact.is_match(trimmed) {
        return false;
    }
    if !regex::Regex::new(r"(?i)(^|\n)\s*options\s*:").expect("regex").is_match(trimmed) {
        return false;
    }
    let folded = trimmed.to_lowercase();
    let options = ["yes, crystallize", "adjust wording", "missing scope"];
    let matched = options.iter().filter(|o| folded.contains(**o)).count();
    if matched < 2 {
        return false;
    }
    let restate = regex::Regex::new(r"(?i)\brestate\b|\bconfirmation\b|\bconfirm(ation|ed|ing)?\b|\bcrystall?ize\b|\bdoes\s+this\s+(capture|match|reflect|summari[sz]e)\b|\bbefore\s+(i|we)\s+(write|finali[sz]e|crystall?ize)\b|\bread\s+only\s+this\s+line\b|\bturn\s+this\s+into\s+(the\s+)?(spec|final)\b|재진술|다시\s*말|확인|확정|정리|요약|맞(습니까|나요|는지)").expect("regex");
    restate.is_match(trimmed)
}

/// 원본 `shouldRescueDeepInterviewPlaintextAskLeak`.
fn rescue_plaintext_leak(skill: &str, state: Option<&Value>, cwd: &Path, session_file: Option<&str>) -> bool {
    if skill != "deep-interview" {
        return false;
    }
    if state.and_then(|s| s.get("active")).and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(state) = state else { return false };
    let phase = state.get("current_phase").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if DI_ABORT_PHASES.contains(&phase.as_str()) {
        return false;
    }
    if spec_crystallized(state, cwd) {
        return false;
    }
    let Some(text) = latest_assistant_text(session_file) else { return false };
    detect_plaintext_ask_leak(&text)
}

/// 원본 `buildSkillStopOutput`.
fn build_skill_stop_output(cwd: &Path, session: Option<&str>, thread: Option<&str>, session_file: Option<&str>) -> Result<Option<Value>, String> {
    // 가드의 세션 해석은 실패를 삼킨다(원본 `workflow-mutation-guard.ts`의 `resolveBoundarySessionId`).
    let Ok(session) = resolve_boundary_session(cwd, session) else { return Ok(None) };
    let entries = visible_entries(cwd, &session);
    if entries.is_empty() {
        return Ok(None);
    }
    let snap = read_json_tolerant(&snapshot_path(cwd, &session));
    let matches_context = |entry: &Value| {
        let entry_session = entry.get("session_id").and_then(Value::as_str).map(str::to_string).or_else(|| snap.as_ref().and_then(|s| s.get("session_id").and_then(Value::as_str)).map(str::to_string));
        let entry_thread = entry.get("thread_id").and_then(Value::as_str).map(str::to_string).or_else(|| snap.as_ref().and_then(|s| s.get("thread_id").and_then(Value::as_str)).map(str::to_string));
        if let Some(es) = entry_session {
            if !es.is_empty() && es != session {
                return false;
            }
        }
        if let (Some(t), Some(et)) = (thread, entry_thread) {
            if !et.is_empty() && et != t {
                return false;
            }
        }
        true
    };
    let active: Vec<Value> = entries.into_iter().filter(|e| SKILLS.contains(&e.get("skill").and_then(Value::as_str).unwrap_or(""))).filter(matches_context).collect();
    if active.is_empty() {
        return Ok(None);
    }
    for entry in active {
        let skill = entry.get("skill").and_then(Value::as_str).unwrap_or("").to_string();
        let key = skill.replace('-', "_");
        let mode = read_validated_mode_state(&mode_path(cwd, &session, &skill));
        let handoff = handoff_required(&skill);
        let state_path = mode_path(cwd, &session, &skill).display().to_string();
        if mode.is_none() && handoff {
            let phase = entry.get("phase").and_then(Value::as_str).or_else(|| snap.as_ref().and_then(|s| s.get("phase").and_then(Value::as_str))).unwrap_or("active");
            let message = format!("GJC handoff skill \"{skill}\" mode-state is missing or corrupt (phase: {phase}; state: {state_path}). {}", handoff_stop_release_guidance(&skill));
            return Ok(Some(stop_block(message, format!("gjc_skill_{key}_mode_state_recovery"))));
        }
        if rescue_plaintext_leak(&skill, mode.as_ref(), cwd, session_file) {
            let message = format!("GJC deep-interview emitted a Deep Interview question/options block as plain text ({state_path}). It must not wait for a prose answer. Continue immediately by calling the ask tool with the Restate gate question and options: Yes, crystallize; Adjust wording; Missing scope; plus free text/custom input.");
            return Ok(Some(stop_block(message, "gjc_skill_deep_interview_plaintext_ask_leak".to_string())));
        }
        if mode_releases_stop(mode.as_ref(), handoff, &skill) {
            if let Some(stale) = stale_mode_release(&skill, cwd, &session) {
                let message = format!("GJC skill \"{skill}\" mode-state reports it released the Stop block ({state_path}), but {stale}. The mode-state is incoherent with authoritative durable state; finish or explicitly clear the pending work before stopping.");
                return Ok(Some(stop_block(message, format!("gjc_skill_{key}_stale_mode_state"))));
            }
            if let Some(uncrystallized) = uncrystallized_deep_interview(&skill, mode.as_ref(), cwd) {
                let message = format!("GJC deep-interview must crystallize before stopping ({state_path}): {uncrystallized}.");
                return Ok(Some(stop_block(message, "gjc_skill_deep_interview_uncrystallized".to_string())));
            }
            continue;
        }
        let phase = mode.as_ref().and_then(|m| m.get("current_phase")).and_then(Value::as_str).map(str::to_string).or_else(|| entry.get("phase").and_then(Value::as_str).map(str::to_string)).or_else(|| snap.as_ref().and_then(|s| s.get("phase").and_then(Value::as_str)).map(str::to_string)).unwrap_or_else(|| "active".to_string());
        if skill == "ultragoal" {
            let (state_name, ug_message) = ultragoal::diagnose(&session_root(cwd, &session));
            if ultragoal::releases_stop(state_name) {
                continue;
            }
            let message = format!("GJC ultragoal verification is blocking stop: {ug_message} Run `gjc ultragoal checkpoint --status complete --quality-gate-json <file>` or record review blockers before stopping.");
            return Ok(Some(stop_block(message, format!("gjc_ultragoal_verification_{state_name}"))));
        }
        let message = if handoff {
            if skill == "deep-interview" && phase.trim().eq_ignore_ascii_case("interviewing") {
                format!("GJC deep-interview is still interviewing and must not stop ({state_path}). Continue the active round immediately: score and persist an answered round, then report progress. Use the ask tool for the next question. Only stop after crystallizing, recording a handoff, or explicitly cancelling the workflow. {}", handoff_stop_release_guidance(&skill))
            } else {
                format!("GJC handoff skill \"{skill}\" must not stop without offering a next step (phase: {phase}; state: {state_path}). {}", handoff_stop_release_guidance(&skill))
            }
        } else {
            format!("GJC skill \"{skill}\" is still active (phase: {phase}; state: {state_path}). Continue or explicitly finish/cancel the skill before stopping.")
        };
        // 원본 `phase.replace(/[^a-z0-9]+/gi, "_").toLowerCase()`.
        let re = regex::Regex::new(r"(?i)[^a-z0-9]+").expect("regex");
        let slugged = re.replace_all(&phase, "_").to_lowercase();
        return Ok(Some(stop_block(message, format!("gjc_skill_{key}_{slugged}"))));
    }
    Ok(None)
}

// ───────────────────────────── 디스패치 ─────────────────────────────

/// 원본 `dispatchGjcNativeSkillHook`. 반환: (이벤트 이름, 출력 JSON).
fn dispatch(payload: &Value) -> Result<(Option<String>, Option<Value>), String> {
    let event = read_hook_event_name(payload);
    let cwd_str = payload_str(payload, &["cwd"]).unwrap_or("").trim().to_string();
    let cwd = if cwd_str.is_empty() { std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")) } else { PathBuf::from(&cwd_str) };
    let session_file = read_session_file(payload, &cwd);

    if event.as_deref() == Some("UserPromptSubmit") {
        let session = resolve_boundary_session(&cwd, read_session_id(payload).as_deref())?;
        let recovery = collect_recovery_context(&cwd, &session);
        let prompt = read_prompt_text(payload);
        let mut delegate_note: Option<String> = None;
        match persist_delegate_host_context(&cwd, read_session_id(payload).as_deref(), read_thread_id(payload).as_deref(), read_turn_id(payload).as_deref(), &prompt) {
            Ok(Some((path, _))) => delegate_note = Some(format!("GJC MCP delegate-flow host context persisted at {}.", path.display())),
            Ok(None) => {}
            Err(e) => log_hook_error(&cwd, "mcp_delegate_host_context_persist_error", &e),
        }
        let skill_state = if !prompt.is_empty() && !detect_delegate_flow(&prompt) {
            match detect_primary_keyword(&prompt) {
                Some(m) => Some(seed_activation(&cwd, &m.skill.clone(), &m.keyword.clone(), &session, read_thread_id(payload).as_deref(), read_turn_id(payload).as_deref())?),
                None => None,
            }
        } else {
            None
        };
        let mut ultragoal_context: Option<String> = None;
        if skill_state.is_none() {
            ultragoal_context = build_active_ultragoal_context(&cwd, &session, read_thread_id(payload).as_deref(), &prompt)?;
            if let Some(ctx) = &ultragoal_context {
                if ctx.starts_with("BLOCK_ULTRAGOAL_COMPLETION:") {
                    return Ok((event, Some(json!({
                        "decision": "block",
                        "reason": ctx,
                        "hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": ctx},
                    }))));
                }
            }
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(state) = &skill_state {
            let config = resolve_effective_skill_config(&cwd);
            parts.push(build_activation_context(state, &sanitized_config_context(&config)));
        } else if let Some(ctx) = ultragoal_context {
            parts.push(ctx);
        }
        if let Some(note) = delegate_note {
            parts.push(note);
        }
        if let Some(rec) = recovery {
            parts.push(rec);
        }
        if let Some(q) = classify_question_only(&prompt) {
            parts.push(q.to_string());
        }
        let additional = parts.join(" ");
        if additional.is_empty() {
            return Ok((event, None));
        }
        return Ok((event, Some(json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": additional}}))));
    }

    if event.as_deref() == Some("Stop") {
        let output = build_skill_stop_output(&cwd, read_session_id(payload).as_deref(), read_thread_id(payload).as_deref(), session_file.as_deref())?;
        return Ok((event, output));
    }

    Ok((event, None))
}

// ───────────────────────────── 오류 기록 ─────────────────────────────

const LOG_DIR_ERROR: &str = "native hook log directory is not a real directory";

fn protected_hook_path(candidate: &Path) -> bool {
    let resolved = candidate;
    if resolved.parent().is_none() {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME") {
        if resolved == Path::new(&home) {
            return true;
        }
    }
    resolved == Path::new("/")
}

fn path_inside(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

/// `<cwd>/.gjc/_session-…/logs`를 심링크를 밟지 않고 만든다(원본 `ensureHookLogDirectory` 근사).
fn ensure_hook_log_directory(cwd: &Path, logs_dir: &Path) -> Result<(), String> {
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let target = logs_dir;
    if !path_inside(&root, target) && !target.starts_with(&root) {
        return Err(LOG_DIR_ERROR.to_string());
    }
    let rel = target.strip_prefix(cwd).map_err(|_| LOG_DIR_ERROR.to_string())?;
    let mut current = cwd.to_path_buf();
    for part in rel.components() {
        let name = part.as_os_str();
        if name.is_empty() || name == "." || name == ".." {
            return Err(LOG_DIR_ERROR.to_string());
        }
        current.push(name);
        let mut created = false;
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(LOG_DIR_ERROR.to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&current) {
                    Ok(()) => created = true,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.to_string()),
                }
                let meta = fs::symlink_metadata(&current).map_err(|e| e.to_string())?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(LOG_DIR_ERROR.to_string());
                }
            }
            Err(e) => return Err(e.to_string()),
        }
        let is_gjc = name == std::ffi::OsStr::new(GJC_DIR);
        if created || !is_gjc {
            tighten_hook_directory(&current)?;
        }
    }
    Ok(())
}

/// 디렉터리 권한을 0700으로 조인다(원본 `tightenHookDirectory`). `/`·홈은 거부.
fn tighten_hook_directory(dir: &Path) -> Result<(), String> {
    if protected_hook_path(dir) {
        return Err(LOG_DIR_ERROR.to_string());
    }
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(LOG_DIR_ERROR.to_string());
    }
    if meta.permissions().mode() & 0o077 == 0 {
        return Ok(());
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let after = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !after.is_dir() || after.permissions().mode() & 0o777 != 0o700 {
        return Err(LOG_DIR_ERROR.to_string());
    }
    Ok(())
}

/// append 0600, 심링크·비정규 파일은 거부(원본 `appendNativeHookLog` 근사).
fn append_native_hook_log(path: &Path, text: &str) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("native hook log path is not a regular file".to_string());
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    use std::io::Write;
    let mut f = opts.open(path).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if meta.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

/// 원본 `logHookError`: 신뢰된 세션이 없으면 stderr JSON 한 줄.
fn log_hook_error(cwd: &Path, kind: &str, error: &str) {
    let entry = json!({"timestamp": now_iso(), "type": kind, "error": error});
    let Some(session) = trusted_coordinator_env("GJC_SESSION_ID", cwd) else {
        eprintln!("{}", serde_json::to_string(&entry).unwrap_or_default());
        return;
    };
    let logs = session_root(cwd, &session).join("logs");
    let date = now_iso().split('T').next().unwrap_or("").to_string();
    let line = format!("{}\n", serde_json::to_string(&entry).unwrap_or_default());
    let _ = ensure_hook_log_directory(cwd, &logs).and_then(|_| append_native_hook_log(&logs.join(format!("native-hook-{date}.jsonl")), &line));
}

// ───────────────────────────── 시험 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 질문_전용_분류() {
        // 원본 `classifyQuestionOnlyPrompt`.
        assert_eq!(classify_question_only("?"), Some(QUESTION_ADVISORY));
        assert_eq!(classify_question_only("what does X do?"), Some(QUESTION_ADVISORY));
        assert_eq!(classify_question_only("  what   does   X   do?  "), Some(QUESTION_ADVISORY));
        assert_eq!(classify_question_only("why is it broken, fix it?"), None);
        assert_eq!(classify_question_only("how do I run this?"), None); // run이 있으면 동작 요청
        assert_eq!(classify_question_only("is this correct?"), Some(QUESTION_ADVISORY));
        assert_eq!(classify_question_only("tell me about x?"), None); // 시작 낱말이 아님
        assert_eq!(classify_question_only("what is x"), None); // ?로 끝나지 않음
        assert_eq!(classify_question_only(""), None);
        assert_eq!(classify_question_only("What is the capital?"), Some(QUESTION_ADVISORY)); // 대소문자 무시
        assert_eq!(classify_question_only("does it work?"), Some(QUESTION_ADVISORY));
        assert_eq!(classify_question_only("should we edit it?"), None); // edit
    }

    #[test]
    fn 위임_흐름_패턴() {
        assert!(detect_delegate_flow("run $gjc-mcp-delegate-flow now"));
        assert!(detect_delegate_flow("$gjc-mcp-delegate-flow"));
        assert!(!detect_delegate_flow("x$gjc-mcp-delegate-flow")); // 앞이 낱말 문자
        assert!(!detect_delegate_flow("$gjc-mcp-delegate-flows")); // 뒤가 낱말 문자
        assert!(!detect_delegate_flow("no activation here"));
    }

    #[test]
    fn 키워드_탐지() {
        let m = detect_primary_keyword("please $ralplan this").expect("match");
        assert_eq!((m.keyword.as_str(), m.skill.as_str()), ("$ralplan", "ralplan"));
        let g = detect_primary_keyword("use $gjc:ultragoal now").expect("match");
        assert_eq!((g.keyword.as_str(), g.skill.as_str()), ("$gjc:ultragoal", "ultragoal"));
        assert!(detect_primary_keyword("/skill:ralplan do it").is_none());
        assert!(detect_primary_keyword("use $foo only").is_none());
        // 명시 호출이 있으면 우선하고, 없는 스킬만 있으면 묵시 검색도 하지 않는다.
        let mixed = detect_primary_keyword("use $foo and $ralplan").expect("mixed");
        assert_eq!(mixed.skill, "ralplan");
        // 명시 호출은 우선순위가 아니라 텍스트 순서다(원본 ).
        let both = detect_primary_keyword("$deep-interview and $ralplan").expect("both");
        assert_eq!(both.skill, "deep-interview");
    }

    #[test]
    fn 관리_경로_검사() {
        // `protected_hook_path`·`path_inside`.
        assert!(protected_hook_path(Path::new("/")));
        assert!(!protected_hook_path(Path::new("/tmp/x/.gjc/_session-s/logs")));
        assert!(path_inside(Path::new("/tmp/x"), Path::new("/tmp/x/.gjc/y")));
        assert!(!path_inside(Path::new("/tmp/x"), Path::new("/tmp/y")));
    }

    #[test]
    fn 세션_인코딩_왕복() {
        assert_eq!(session_id_from_dir("_session-s-1").as_deref(), Some("s-1"));
        assert_eq!(session_id_from_dir(&format!("_session-{}", encode_session("../evil"))).as_deref(), Some("../evil"));
        assert!(unsafe_session("../evil"));
        assert!(!unsafe_session("s-1"));
        assert_eq!(session_id_from_dir("plain"), None);
    }

    #[test]
    fn 탭_직렬화() {
        let v = json!({"a": 1, "b": {"c": null}, "d": [true]});
        let text = tab_pretty(&v, 0);
        assert!(text.starts_with("{\n\t\"a\": 1,"), "{text}");
        assert!(text.contains("\t\t\"c\": null"), "{text}");
    }

    #[test]
    fn bun_오류_문구() {
        assert_eq!(bun_json_error("{bad"), "JSON Parse error: Expected '}'");
        assert_eq!(bun_json_error("{"), "JSON Parse error: Expected '}'");
        assert_eq!(bun_json_error("not json"), "JSON Parse error: Unexpected identifier \"not\"");
        assert_eq!(bun_json_error("{'single'}"), "JSON Parse error: Single quotes (') are not allowed in JSON");
    }

    #[test]
    fn 유효_설정_기본값() {
        let text = sanitized_config_context(&merge_skill_config(&[]));
        assert!(text.contains("enabled=true, enableSkillCommands=true"), "{text}");
        assert!(text.contains("trustProjectSkills=unset"), "{text}");
        assert!(text.contains("enableCodexUser=false, enableClaudeUser=false, enableClaudeProject=false"), "{text}");
        assert!(text.contains("project=true; user=true"), "{text}");
        assert!(text.ends_with("Custom skill directories: count=0."), "{text}");
    }

    #[test]
    fn 유효_설정_합치기() {
        let t = tempfile::tempdir().unwrap();
        let agent = t.path().join("config.yml");
        fs::write(&agent, "skills:\n  enabled: false\n  trustProjectSkills: false\n  customDirectories: [mine]\ndisabledExtensions: [skill:x]\n").unwrap();
        let project = t.path().join("p.yml");
        fs::write(&project, "skills:\n  enableClaudeUser: true\n").unwrap();
        let text = sanitized_config_context(&merge_skill_config(&[agent, project]));
        assert!(text.contains("enabled=false"), "{text}");
        assert!(text.contains("trustProjectSkills=false"), "{text}");
        assert!(text.contains("enableClaudeUser=true"), "{text}");
        assert!(text.contains("project=false; user=true"), "{text}");
        assert!(text.contains("disabledSkillExtensions.count=1"), "{text}");
        assert!(text.contains("Custom skill directories: count=1."), "{text}");
    }
}

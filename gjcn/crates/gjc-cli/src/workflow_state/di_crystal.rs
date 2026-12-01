//! `gjcn deep-interview --crystallize --input <JSON|@파일> --slug S [--session-id ID] [--json]`: 대화 기록을 근거로 심화 면접 결정(Crystal)을
//! 만들고, 준비됐으면(`ready`) 판 번호가 붙은 명세 `specs/deep-interview-<slug>-v<N>.md`로 게시한다(원본 `deep-interview-runtime.ts`의
//! `handleCrystallize`·`handleCrystallizeUnlocked`·`authoritativeConversationSnapshot`과 그 검증들).
//!
//! - 대화 근거는 세션 기록(JSONL)에서 직접 읽는다: `GJC_SESSION_FILE`(프로젝트 `.gjc` 안의 관리 기록만), 없으면 프로젝트 `.gjc`의 관리 기록과
//!   에이전트 세션 폴더에서 머리글의 세션 id·작업 폴더가 맞는 것을 찾는다. 입력 스냅숏은 그 기록의 꼬리와 글자 그대로 같아야 한다.
//! - 게시는 거래 기록(`state/transactions/<id>.json`)을 남기며 산출물 → 색인 → 상태 순서로 하고, 끝나면 기록을 지운다.
//!   중간에 멈춘 이전 게시는 다음 실행이 검증해 닫는다.
//!
//! 상태 파일(전체)과 색인(줄 붙이기)은 원본처럼 잠근다. 아직 없는 것: 읽는 동안 파일 동일성(inode) 재확인, 관리 세션 범위(`managed-session-scope`)의
//! 후보 검증(여기서는 세션 폴더와 옛 폴더의 `*.jsonl`을 모두 후보로 보고 머리글로 고른다).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::di_crystal_core::{self as core, Message, Snapshot};
use super::di_crystal_text::{js_trim, nfc};
use super::di_spec::{self, Row};
use super::ralplan::{Existing, Res, assert_safe_component, fail, flag_value, has_flag, normalize, read_existing};
use super::{AuditLine, CliOutcome, ReceiptSpec, Store, di_seed, di_stage, encode_session, maint, now_iso, ralplan_write};

const SKILL: &str = "deep-interview";
const MAX_MESSAGES: usize = 200;
const MAX_JOURNAL_BYTES: u64 = 64 * 1024;
const MAX_STRUCTURED: usize = 100_000;
const MAX_ARTIFACT_BYTES: u64 = (MAX_STRUCTURED * 4 + 4096) as u64;
const TRANSCRIPT_MAX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_INPUT_BYTES: u64 = 1_000_000;
const PROJECT_SCAN_MAX_DIRECTORIES: usize = 4096;
const PROJECT_SCAN_MAX_FILES: usize = 1000;
const SESSION_VERSION: f64 = 5.0;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
const NON_TEXT_TYPES: [&str; 8] = ["image", "audio", "video", "file", "content", "toolCall", "thinking", "redactedThinking"];
const LIFECYCLES: [&str; 4] = ["ready", "needs-questions", "stale", "superseded"];
const DELTA_KINDS: [&str; 5] = ["none", "additive", "intent-changed", "goal-replaced", "stale"];

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_item_id(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// JS `Number.isSafeInteger`.
fn safe_int(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.fract() == 0.0 && f.abs() <= MAX_SAFE)
}

fn json_text(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn pretty(v: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())
}

/// 원본 `readBoundedFileBytes`.
fn read_bounded(path: &Path, max: u64, label: &str, allow_missing: bool) -> Res<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return if allow_missing { Ok(None) } else { Err(fail(2, format!("{label} is missing"))) };
        }
        Err(_) => return Err(fail(2, format!("failed to read {label}"))),
    };
    if meta.file_type().is_symlink() {
        return Err(fail(2, format!("{label} must not be a symlink")));
    }
    if !meta.is_file() {
        return Err(fail(2, format!("{label} is not a regular file")));
    }
    if meta.len() > max {
        return Err(fail(2, format!("{label} exceeds the bounded read limit")));
    }
    fs::read(path).map(Some).map_err(|_| fail(2, format!("failed to read {label}")))
}

/// 원본 `boundedUtf8`.
fn utf8(bytes: Vec<u8>, label: &str) -> Res<String> {
    String::from_utf8(bytes).map_err(|_| fail(2, format!("{label} is not valid UTF-8")))
}

/// 원본 `isSamePathIdentity`.
fn same_identity(recorded: Option<&Value>, expected: &Path) -> bool {
    let Some(recorded) = recorded.and_then(Value::as_str).filter(|s| !s.is_empty()) else { return false };
    let recorded = normalize(Path::new(recorded));
    recorded == normalize(expected) || di_spec::physical_identity(&recorded) == di_spec::physical_identity(expected)
}

// ───────────────────────────── 인자·입력 ─────────────────────────────

/// 원본 `anchorInputFileArgs`: `--input @상대경로`를 부른 폴더 기준 절대 경로로 바꾼다(앞 공백은 둔다).
fn anchor_input_args(args: &[String], invocation_cwd: &Path) -> Vec<String> {
    args.iter()
        .enumerate()
        .map(|(i, arg)| {
            if i == 0 || args[i - 1] != "--input" {
                return arg.clone();
            }
            let body = arg.trim_start();
            let Some(rest) = body.strip_prefix('@') else { return arg.clone() };
            format!("{}@{}", &arg[..arg.len() - body.len()], display(&normalize(&invocation_cwd.join(rest))))
        })
        .collect()
}

/// 원본 `assertCrystallizeArgs`.
fn assert_args(args: &[String]) -> Res<()> {
    let mut value_expected = false;
    for arg in args {
        if value_expected {
            value_expected = false;
            continue;
        }
        if matches!(arg.as_str(), "--input" | "--session-id" | "--slug") {
            value_expected = true;
            continue;
        }
        if matches!(arg.as_str(), "--crystallize" | "--json") {
            continue;
        }
        return Err(fail(2, format!("unsupported crystallize argument: {arg}")));
    }
    if value_expected {
        return Err(fail(2, "crystallize option requires a value"));
    }
    if flag_value(args, "--slug").is_none_or(|s| js_trim(s).is_empty()) {
        return Err(fail(2, "--slug is required for deep-interview --crystallize"));
    }
    Ok(())
}

/// 원본 `readCrystallizeInput`.
fn read_input(raw: Option<&str>, cwd: &Path) -> Res<Map<String, Value>> {
    let Some(raw) = raw.map(js_trim).filter(|s| !s.is_empty()) else { return Err(fail(2, "--input is required for deep-interview --crystallize")) };
    let mut text = raw.to_string();
    if let Some(rel) = raw.strip_prefix('@') {
        let path = normalize(&cwd.join(rel));
        let failed = |m: String| fail(2, format!("failed to read --input file {}: {m}", display(&path)));
        let meta = fs::metadata(&path).map_err(|e| failed(di_stage::errno_text(&e, "stat", &path)))?;
        if !meta.is_file() || meta.len() > MAX_INPUT_BYTES {
            return Err(failed("input file exceeds 1 MiB".into()));
        }
        let bytes = fs::read(&path).map_err(|e| failed(di_stage::errno_text(&e, "open", &path)))?;
        text = String::from_utf8_lossy(&bytes).into_owned();
    }
    if text.chars().count() > MAX_INPUT_BYTES as usize {
        return Err(fail(2, "crystallize input exceeds 1 MiB"));
    }
    let parsed = di_stage::parse_js_json(&text).map_err(|e| fail(2, format!("--input is not valid JSON: {e}")))?;
    // 원본 `assertDeepInterviewStructuredResponseWithinLimit`(일반 오류라 종료 1).
    di_stage::assert_text_limit(&json!(json_text(&parsed)), MAX_STRUCTURED, "structured deep-interview response").map_err(|e| fail(1, e))?;
    match parsed {
        Value::Object(m) => Ok(m),
        _ => Err(fail(2, "crystallize input must be a JSON object")),
    }
}

/// 원본 `resolveGjcSessionForWrite`: 플래그 → 입력 `session_id` → `GJC_SESSION_ID`(실패는 종료 1).
fn resolve_session(args: &[String], payload: Option<&Value>, env_session: Option<&str>) -> Res<String> {
    let checked = |id: &str| -> Res<String> {
        if id == "." || id == ".." || id.contains('/') || id.contains('\\') {
            return Err(fail(1, "session id must be a single path component (no separators or traversal)"));
        }
        Ok(id.to_string())
    };
    if let Some(flag) = flag_value(args, "--session-id") {
        let trimmed = flag.trim();
        if trimmed.is_empty() {
            return Err(fail(1, "--session-id was provided but blank; pass a non-empty session id or omit the flag"));
        }
        return checked(trimmed);
    }
    if let Some(p) = payload.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return checked(p);
    }
    if let Some(e) = env_session.map(str::trim).filter(|s| !s.is_empty()) {
        return checked(e);
    }
    Err(fail(1, "a session id is required to write state: pass --session-id, payload session_id, or set GJC_SESSION_ID"))
}

// ───────────────────────────── 세션 기록 ─────────────────────────────

/// 원본 `isProjectSessionTranscriptPath`.
fn is_project_transcript(root: &Path, file: &Path) -> bool {
    if file.parent().and_then(Path::file_name).is_some_and(|n| n == ".staging") {
        return false;
    }
    let Ok(rel) = file.strip_prefix(root) else { return false };
    let segments: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if segments.iter().any(|s| s == ".staging") {
        return false;
    }
    let parent = segments.len().checked_sub(2).map(|i| segments[i].as_str());
    parent == Some("agent-session") || segments.iter().any(|s| s == "sessions")
}

/// 원본 `readAuthorizedProjectSessionTranscript`: 프로젝트 `.gjc` 안의 관리 기록을 심링크 없이 읽는다(아니면 `None`).
fn read_authorized(root: &Path, file: &Path) -> Option<Vec<u8>> {
    if !is_project_transcript(root, file) {
        return None;
    }
    let mut dir = root.to_path_buf();
    let rel_dir = file.parent()?.strip_prefix(root).ok()?;
    let mut parents = vec![dir.clone()];
    for part in rel_dir.components() {
        dir.push(part.as_os_str());
        parents.push(dir.clone());
    }
    for parent in &parents {
        let meta = fs::symlink_metadata(parent).ok()?;
        if !meta.is_dir() {
            return None;
        }
    }
    let meta = fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || meta.len() > TRANSCRIPT_MAX_BYTES {
        return None;
    }
    fs::read(file).ok().filter(|b| b.len() as u64 <= TRANSCRIPT_MAX_BYTES)
}

/// 원본 `listProjectSessionTranscriptFiles`.
fn list_project_transcripts(cwd: &Path) -> Vec<PathBuf> {
    let root = cwd.join(".gjc");
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let mut directories = vec![root.clone()];
    let mut files = Vec::new();
    let mut scanned = 0;
    while scanned < PROJECT_SCAN_MAX_DIRECTORIES {
        let Some(directory) = directories.pop() else { break };
        scanned += 1;
        let Ok(entries) = fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = directory.join(&name);
            if kind.is_dir() {
                if name != ".staging" {
                    directories.push(path);
                }
                continue;
            }
            if kind.is_file() && !name.starts_with('.') && name.ends_with(".jsonl") && is_project_transcript(&root, &path) {
                files.push(path);
                if files.len() >= PROJECT_SCAN_MAX_FILES {
                    return files;
                }
            }
        }
    }
    files
}

/// 세션 기록에서 읽은 대화(원본 `authoritativeConversationSnapshot`의 결과).
pub(super) struct Live {
    pub(super) revision: u64,
    pub(super) messages: Vec<Message>,
    /// 읽은 세션 기록 파일(원본 `transcriptPath`)과 읽은 바이트의 sha256(`transcriptSha256`).
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

/// 결정화 근거가 될 세션 기록 파일을 고른다.
fn find_transcript(cwd: &Path, session_id: &str, invocation_cwd: &Path, session_file_env: Option<&str>) -> Res<PathBuf> {
    let root = cwd.join(".gjc");
    if let Some(file) = session_file_env.map(js_trim).filter(|s| !s.is_empty()) {
        let path = normalize(&invocation_cwd.join(file));
        let explicit = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) && fs::canonicalize(&path).is_ok_and(|real| real == path) && read_authorized(&root, &path).is_some();
        if !explicit {
            return Err(fail(2, "GJC_SESSION_FILE is not a managed canonical session transcript"));
        }
        return Ok(path);
    }
    let mut lexical: Vec<String> = Vec::new();
    for candidate in list_project_transcripts(cwd) {
        if candidate.strip_prefix(&root).is_ok_and(|rel| rel.components().count() >= 2) {
            lexical.push(display(&candidate));
        }
    }
    let Ok(paths) = gjc_session::paths::Paths::from_env() else { return Err(fail(2, "managed session transcript scope is unavailable")) };
    for file in gjc_session::session::list_files(&paths, cwd) {
        lexical.push(display(&normalize(&file.path)));
    }
    lexical.sort();
    lexical.dedup();
    if lexical.len() > 1000 {
        return Err(fail(2, "session transcript discovery exceeded the bounded candidate limit"));
    }
    let mut canonical: Vec<String> = lexical
        .into_iter()
        .filter(|c| fs::symlink_metadata(c).is_ok_and(|m| m.is_file()) && fs::canonicalize(c).is_ok_and(|real| display(&real) == *c))
        .collect();
    canonical.sort();
    for candidate in canonical {
        let path = PathBuf::from(&candidate);
        let bytes = match read_authorized(&root, &path) {
            Some(b) => b,
            None => match read_bounded(&path, TRANSCRIPT_MAX_BYTES, "session transcript", true) {
                Ok(Some(b)) => b,
                _ => continue,
            },
        };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        let first = text.split('\n').next().unwrap_or("");
        let Ok(header) = serde_json::from_str::<Value>(first.strip_suffix('\r').unwrap_or(first)) else { continue };
        if header.get("id").and_then(Value::as_str) == Some(session_id) && header.get("cwd").and_then(Value::as_str).is_some_and(|c| di_spec::physical_identity(Path::new(c)) == cwd) {
            return Ok(path);
        }
    }
    Err(fail(2, "an authenticated session transcript is required for crystallization"))
}

fn has_key(o: &Map<String, Value>, key: &str) -> bool {
    o.contains_key(key)
}

fn parent_ok(o: &Map<String, Value>) -> bool {
    matches!(o.get("parentId"), Some(Value::Null | Value::String(_)))
}

/// 원본 `validateTranscriptRecords`.
fn validate_records(records: &[Map<String, Value>]) -> Res<()> {
    let bad = |m: &str| fail(2, format!("live session transcript {m}"));
    if records.first().is_none_or(|r| r.get("type").and_then(Value::as_str) != Some("session")) {
        return Err(bad("must begin with one session header"));
    }
    if records.iter().filter(|r| r.get("type").and_then(Value::as_str) == Some("session")).count() != 1 {
        return Err(bad("has multiple session headers"));
    }
    let header = &records[0];
    if header.get("id").and_then(Value::as_str).is_none_or(|s| js_trim(s).is_empty()) || !header.get("cwd").is_some_and(Value::is_string) {
        return Err(bad("header is malformed"));
    }
    let version = match header.get("version") {
        None => 1.0,
        v => safe_int(v).filter(|v| *v >= 1.0).ok_or_else(|| bad("header is malformed"))?,
    };
    let body = &records[1..];
    let kind = |r: &Map<String, Value>| r.get("type").and_then(Value::as_str).map(str::to_string);
    let entries: Vec<&Map<String, Value>> = body.iter().filter(|r| !matches!(kind(r).as_deref(), Some("header_patch" | "entry_patch"))).collect();
    let branch = entries.iter().any(|e| has_key(e, "id") || has_key(e, "parentId"));
    if version >= 2.0 || branch {
        let mut ids: Vec<&str> = Vec::new();
        for entry in &entries {
            let id = entry.get("id").and_then(Value::as_str);
            if !entry.get("type").is_some_and(Value::is_string) || id.is_none_or(|s| js_trim(s).is_empty()) || !parent_ok(entry) {
                return Err(bad("branch metadata is malformed"));
            }
            let id = id.unwrap_or_default();
            if ids.contains(&id) {
                return Err(bad("branch contains duplicate IDs"));
            }
            ids.push(id);
        }
        for entry in &entries {
            if let Some(parent) = entry.get("parentId").and_then(Value::as_str)
                && !ids.contains(&parent)
            {
                return Err(bad("branch has a missing parent"));
            }
        }
    }
    for record in body {
        let keys_ok = |allowed: &[&str]| record.keys().all(|k| allowed.contains(&k.as_str()));
        match kind(record).as_deref() {
            Some("header_patch") if !record.get("patch").is_some_and(Value::is_object) || !keys_ok(&["type", "patch"]) => return Err(bad("contains malformed branch metadata")),
            Some("entry_patch") if !record.get("entryId").is_some_and(Value::is_string) || !record.get("patch").is_some_and(Value::is_object) || !keys_ok(&["type", "entryId", "patch"]) => {
                return Err(bad("contains malformed branch metadata"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// 원본 `parseSessionEntries`(`buildFileEntriesFromRecords`): 판 4 이상이면 머리글·항목 고침 기록을 반영하고 고침 기록은 뺀다.
fn build_entries(records: Vec<Map<String, Value>>) -> Option<Vec<Map<String, Value>>> {
    let header_version = records.iter().find(|r| r.get("type").and_then(Value::as_str) == Some("session")).and_then(|h| h.get("version").cloned());
    if let Some(v) = &header_version
        && !v.as_f64().is_some_and(|f| f.fract() == 0.0 && f <= SESSION_VERSION)
    {
        return None;
    }
    let mut entries: Vec<Map<String, Value>> = Vec::new();
    let mut header_index: Option<usize> = None;
    for record in records {
        let patches_apply = header_index.and_then(|i| entries[i].get("version").and_then(Value::as_f64)).is_some_and(|v| v >= 4.0);
        match record.get("type").and_then(Value::as_str) {
            Some("header_patch") => {
                if patches_apply && let Some(patch) = header_patch(&record) {
                    let header = &mut entries[header_index.unwrap_or(0)];
                    for (key, value) in patch {
                        if key != "starred" || header.get("starredPatchVersion").and_then(Value::as_f64) == Some(1.0) {
                            header.insert(key, value);
                        }
                    }
                }
                continue;
            }
            Some("entry_patch") => {
                let patch = record.get("patch").and_then(Value::as_object);
                let valid = record.get("entryId").is_some_and(Value::is_string)
                    && patch.is_some_and(|p| p.keys().all(|k| k == "message") && p.get("message").is_none_or(Value::is_object))
                    && record.keys().all(|k| matches!(k.as_str(), "type" | "entryId" | "patch"));
                if patches_apply && valid && let Some(message) = patch.and_then(|p| p.get("message")) {
                    let target = record.get("entryId").and_then(Value::as_str);
                    if let Some(entry) = entries.iter_mut().rev().find(|e| e.get("type").and_then(Value::as_str) != Some("session") && e.get("id").and_then(Value::as_str) == target)
                        && entry.get("type").and_then(Value::as_str) == Some("message")
                    {
                        entry.insert("message".into(), message.clone());
                    }
                }
                continue;
            }
            Some("session") if header_index.is_none() => header_index = Some(entries.len()),
            _ => {}
        }
        entries.push(record);
    }
    Some(entries)
}

/// 원본 `isHeaderPatchRecord`: 고칠 수 있는 머리글 키만 있을 때 그 키들.
fn header_patch(record: &Map<String, Value>) -> Option<Map<String, Value>> {
    let patch = record.get("patch")?.as_object()?;
    if !record.keys().all(|k| k == "type" || k == "patch") || !patch.keys().all(|k| matches!(k.as_str(), "cwd" | "title" | "titleSource" | "starred")) {
        return None;
    }
    let ok = patch.get("cwd").is_none_or(Value::is_string)
        && patch.get("title").is_none_or(Value::is_string)
        && patch.get("titleSource").is_none_or(|v| v == "auto" || v == "user")
        && patch.get("starred").is_none_or(Value::is_boolean);
    ok.then(|| patch.clone())
}

/// 원본 `activeSessionEntries`: 가지 기록이면 마지막 항목에서 부모를 따라 올라간 줄기.
fn active_entries(entries: &[Map<String, Value>]) -> Res<Vec<&Map<String, Value>>> {
    let body: Vec<&Map<String, Value>> = entries.iter().skip(1).collect();
    if body.is_empty() || !body.iter().any(|e| has_key(e, "id") || has_key(e, "parentId")) {
        return Ok(body);
    }
    let bad = |m: &str| fail(2, format!("live session transcript {m}"));
    let mut by_id: Vec<(&str, &Map<String, Value>)> = Vec::new();
    for entry in &body {
        let id = entry.get("id").and_then(Value::as_str).filter(|s| !js_trim(s).is_empty());
        let Some(id) = id.filter(|_| parent_ok(entry)) else { return Err(bad("branch metadata is malformed")) };
        if by_id.iter().any(|(k, _)| *k == id) {
            return Err(bad("branch contains duplicate IDs"));
        }
        by_id.push((id, entry));
    }
    let find = |id: &str| by_id.iter().find(|(k, _)| *k == id).map(|(_, e)| *e);
    for entry in &body {
        if let Some(parent) = entry.get("parentId").and_then(Value::as_str)
            && find(parent).is_none()
        {
            return Err(bad("branch has a missing parent"));
        }
    }
    let mut branch: Vec<&Map<String, Value>> = Vec::new();
    let mut visited: Vec<&str> = Vec::new();
    let mut current = body.last().copied();
    while let Some(entry) = current {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        if visited.contains(&id) {
            return Err(bad("branch contains a cycle"));
        }
        visited.push(id);
        branch.push(entry);
        let Some(parent) = entry.get("parentId").and_then(Value::as_str) else { break };
        current = find(parent);
        if current.is_none() {
            return Err(bad("branch has a missing parent"));
        }
    }
    branch.reverse();
    Ok(branch)
}

/// 기록의 메시지 하나를 결정화 근거 글로 바꾼다.
fn project_message(index: usize, message: &Value) -> Res<Message> {
    let Some(m) = message.as_object() else { return Err(fail(2, "live session transcript contains a malformed message")) };
    let Some(raw_role) = m.get("role").and_then(Value::as_str) else { return Err(fail(2, "live session transcript contains a malformed message")) };
    let tool_like = matches!(raw_role, "bashExecution" | "pythonExecution" | "fileMention");
    let role = if raw_role == "user" && (m.get("attribution").and_then(Value::as_str) == Some("agent") || m.get("synthetic") == Some(&Value::Bool(true))) {
        "developer"
    } else if matches!(raw_role, "custom" | "hookMessage") {
        "system"
    } else if tool_like {
        "tool"
    } else {
        raw_role
    };
    if !core::ROLES.contains(&role) {
        return Err(fail(2, "live session transcript contains an unsupported message role"));
    }
    let content = if tool_like {
        format!("[{raw_role} sha256:{}]", sha256_hex(json_text(message).as_bytes()))
    } else {
        match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => {
                let mut out = String::new();
                for part in parts {
                    let unsupported = || fail(2, "live session transcript contains unsupported message content");
                    let p = part.as_object().ok_or_else(unsupported)?;
                    let kind = p.get("type").and_then(Value::as_str).ok_or_else(unsupported)?;
                    if kind == "text" {
                        out.push_str(p.get("text").and_then(Value::as_str).ok_or_else(|| fail(2, "live session transcript contains malformed text content"))?);
                    } else if NON_TEXT_TYPES.contains(&kind) {
                        out.push_str(&format!("[{kind}]"));
                    } else {
                        return Err(unsupported());
                    }
                }
                out
            }
            _ => return Err(fail(2, "live session transcript contains malformed message content")),
        }
    };
    Ok(Message { index: index as u64, role: role.to_string(), content: js_trim(&nfc(&content)).to_string() })
}

/// 원본 `authoritativeConversationSnapshot`.
pub(super) fn live_snapshot(cwd: &Path, session_id: &str, invocation_cwd: &Path, session_file_env: Option<&str>) -> Res<Live> {
    let file = find_transcript(cwd, session_id, invocation_cwd, session_file_env)?;
    let bytes = match read_authorized(&cwd.join(".gjc"), &file) {
        Some(b) => b,
        None => read_bounded(&file, TRANSCRIPT_MAX_BYTES, "live session transcript", false)?.unwrap_or_default(),
    };
    let sha256 = sha256_hex(&bytes);
    let text = utf8(bytes, "live session transcript")?;
    let mut records: Vec<Map<String, Value>> = Vec::new();
    for line in text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        if js_trim(line).is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(m)) => records.push(m),
            _ => return Err(fail(2, "live session transcript is malformed")),
        }
    }
    validate_records(&records)?;
    let Some(entries) = build_entries(records) else { return Err(fail(2, "live session transcript is unavailable")) };
    let header = &entries[0];
    let identity_ok = header.get("type").and_then(Value::as_str) == Some("session")
        && header.get("id").and_then(Value::as_str) == Some(session_id)
        && header.get("cwd").and_then(Value::as_str).is_some_and(|c| di_spec::physical_identity(Path::new(c)) == cwd);
    if !identity_ok {
        return Err(fail(2, "live session transcript identity mismatch"));
    }
    let mut messages = Vec::new();
    for entry in active_entries(&entries)? {
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        messages.push(project_message(messages.len(), entry.get("message").unwrap_or(&Value::Null))?);
    }
    if messages.is_empty() {
        return Err(fail(2, "live session transcript has no messages"));
    }
    Ok(Live { revision: messages.len() as u64, messages, path: file, sha256 })
}

// ───────────────────────────── 저장된 결정 ─────────────────────────────

/// 원본 `parseCrystalSnapshot`(글은 그대로 둔다).
fn parse_snapshot(value: Option<&Value>, label: &str) -> Res<Snapshot> {
    let malformed = || fail(2, format!("{label} is malformed"));
    let o = value.and_then(Value::as_object).ok_or_else(malformed)?;
    let (Some(revision), Some(start), Some(end)) = (safe_int(o.get("revision")), safe_int(o.get("start")), safe_int(o.get("end"))) else { return Err(malformed()) };
    let Some(raw) = o.get("messages").and_then(Value::as_array) else { return Err(malformed()) };
    if revision < 0.0 || start < 0.0 || end < start || raw.len() as f64 != end - start + 1.0 || raw.len() > MAX_MESSAGES {
        return Err(malformed());
    }
    let mut messages = Vec::with_capacity(raw.len());
    for (i, entry) in raw.iter().enumerate() {
        let bad = || fail(2, format!("{label} contains a malformed message"));
        let e = entry.as_object().ok_or_else(bad)?;
        let index = safe_int(e.get("index")).filter(|x| *x == start + i as f64).ok_or_else(bad)?;
        let role = e.get("role").and_then(Value::as_str).filter(|r| core::ROLES.contains(r)).ok_or_else(bad)?;
        let content = e.get("content").and_then(Value::as_str).ok_or_else(bad)?;
        messages.push(Message { index: index as u64, role: role.to_string(), content: content.to_string() });
    }
    let digest = o.get("digest").and_then(Value::as_str).filter(|d| is_hex64(d)).ok_or_else(|| fail(2, format!("{label} digest is invalid")))?;
    let (revision, start, end) = (revision as u64, start as u64, end as u64);
    if core::snapshot_digest(revision, start, end, &messages) != digest {
        return Err(fail(2, format!("{label} digest mismatch")));
    }
    Ok(Snapshot { revision, start, end, digest: digest.to_string(), messages })
}

/// 원본 `parseStoredCrystal`.
pub(super) fn parse_stored(value: &Value) -> Res<()> {
    let invalid = |m: &str| fail(2, format!("stored Crystal {m}"));
    let Some(o) = value.as_object() else { return Err(invalid("is invalid")) };
    if o.get("schema_version").and_then(Value::as_f64) != Some(1.0) || safe_int(o.get("spec_version")).is_none_or(|v| v < 1.0) || o.get("lifecycle").and_then(Value::as_str).is_none_or(|l| !LIFECYCLES.contains(&l)) {
        return Err(invalid("is invalid"));
    }
    if o.get("execution_approval").and_then(Value::as_str) != Some("not-approved") {
        return Err(invalid("execution approval is invalid"));
    }
    parse_snapshot(o.get("source"), "stored Crystal source")?;
    let Some(items) = o.get("items").and_then(Value::as_array).filter(|a| !a.is_empty() && a.len() <= 128) else { return Err(invalid("items are invalid")) };
    let mut ids: Vec<&str> = Vec::new();
    for item in items {
        let Some(i) = item.as_object() else { return Err(invalid("items are invalid")) };
        let id = i.get("id").and_then(Value::as_str).filter(|s| !js_trim(s).is_empty() && is_item_id(s) && !ids.contains(s));
        let kind_ok = i.get("kind").and_then(Value::as_str).is_some_and(|k| core::ITEM_KINDS.contains(&k));
        let class = i.get("classification").and_then(Value::as_str).filter(|c| core::CLASSIFICATIONS.contains(c));
        let statement_ok = i.get("statement").and_then(Value::as_str).is_some_and(|s| !js_trim(s).is_empty());
        let (Some(id), true, Some(class), true) = (id, kind_ok, class, statement_ok) else { return Err(invalid("items are invalid")) };
        if class == "confirmed" {
            let anchor = i.get("anchor").and_then(Value::as_object);
            if anchor.is_none_or(|a| safe_int(a.get("message_index")).is_none() || !a.get("quote").is_some_and(Value::is_string)) {
                return Err(invalid("confirmed item anchor is invalid"));
            }
        }
        ids.push(id);
    }
    let delta = o.get("delta").and_then(Value::as_object);
    let Some(delta) = delta.filter(|d| d.get("kind").and_then(Value::as_str).is_some_and(|k| DELTA_KINDS.contains(&k))) else { return Err(invalid("delta is invalid")) };
    let lists: Vec<Option<&Vec<Value>>> = ["changed_ids", "added_ids", "preserved_ids"].iter().map(|k| delta.get(*k).and_then(Value::as_array)).collect();
    if lists.iter().any(Option::is_none) || !delta.get("approval_invalidated").is_some_and(Value::is_boolean) || lists.iter().flatten().flat_map(|l| l.iter()).any(|id| id.as_str().is_none_or(|s| !is_item_id(s))) {
        return Err(invalid("delta is invalid"));
    }
    for field in ["open_gaps", "conflicts"] {
        if o.get(field).and_then(Value::as_array).is_none_or(|a| a.iter().any(|x| !x.is_string())) {
            return Err(invalid("resolution fields are invalid"));
        }
    }
    for field in ["removed_ids", "pending_removals"] {
        if let Some(v) = o.get(field)
            && v.as_array().is_none_or(|a| a.iter().any(|x| x.as_str().is_none_or(|s| !is_item_id(s))))
        {
            return Err(invalid("removal fields are invalid"));
        }
    }
    if let Some(v) = o.get("removed_item_anchors")
        && v.as_array().is_none_or(|a| a.iter().any(|x| x.get("item").and_then(Value::as_str).is_none_or(|s| !is_item_id(s)) || !x.is_object()))
    {
        return Err(invalid("removal anchors are invalid"));
    }
    Ok(())
}

/// 원본 `verifyCrystalSourceAgainstLive`.
pub(super) fn verify_source(crystal: &Value, live: &Live) -> Res<Snapshot> {
    let source = parse_snapshot(crystal.get("source"), "stored Crystal source")?;
    if source.end as usize >= live.messages.len() {
        return Err(fail(2, "stored Crystal source is outside the live transcript"));
    }
    if live.messages[source.start as usize..=source.end as usize] != source.messages[..] {
        return Err(fail(2, "stored Crystal source evidence does not match the live transcript"));
    }
    Ok(source)
}

// ───────────────────────────── 게시 ─────────────────────────────

/// 게시에 쓰는 경로들.
struct Ctx<'a> {
    store: &'a Store,
    session_id: &'a str,
    specs_root: PathBuf,
    index: PathBuf,
    state_path: PathBuf,
}

impl Ctx<'_> {
    fn canonical(&self, value: &str) -> Res<PathBuf> {
        di_spec::canonical_publication_path(&self.specs_root, Path::new(value), &self.store.cwd)
    }
    fn catalog(&self) -> Res<Vec<Row>> {
        di_spec::read_catalog(self.store, &self.specs_root, &self.index)
    }
    fn journal_path(&self, mutation_id: &str) -> PathBuf {
        self.store.state_dir().join("transactions").join(format!("{}.json", encode_session(mutation_id)))
    }
}

fn rows_for<'a>(catalog: &'a [Row], target: &Path) -> Vec<&'a Row> {
    let canonical = normalize(target);
    catalog.iter().filter(|r| r.canonical == canonical).collect()
}

/// 원본 `crystalMutationId`.
fn mutation_id(session_id: &str, spec_version: u64, slug: &str, spec_path: &str) -> String {
    format!("crystal:{session_id}:{spec_version}:{}", sha256_hex(format!("{slug}\0{}", display(&normalize(Path::new(spec_path)))).as_bytes()))
}

/// 원본 `verifyPublishedArtifactIndex`.
fn verify_published(ctx: &Ctx, spec_path: &str, spec_hash: &str, crystal: Option<&Value>) -> Res<()> {
    if !is_hex64(spec_hash) {
        return Err(fail(2, "published Crystal hash is invalid"));
    }
    let canonical = ctx.canonical(spec_path)?;
    let catalog = ctx.catalog()?;
    if !rows_for(&catalog, &canonical).iter().any(|r| r.value["sha256"].as_str() == Some(spec_hash)) {
        return Err(fail(2, "published Crystal index verification failed"));
    }
    let artifact = read_bounded(&canonical, MAX_ARTIFACT_BYTES, "published Crystal artifact", false)?.unwrap_or_default();
    if sha256_hex(&artifact) != spec_hash {
        return Err(fail(2, "published Crystal artifact verification failed"));
    }
    if let Some(crystal) = crystal
        && sha256_hex(core::crystal_markdown(crystal).as_bytes()) != spec_hash
    {
        return Err(fail(2, "published Crystal artifact does not match stored Crystal"));
    }
    Ok(())
}

/// 원본 `parseCrystalMutationId`.
fn parse_mutation_id(mutation_id: &str, session_id: &str) -> Res<u64> {
    let Some(suffix) = mutation_id.strip_prefix(&format!("crystal:{session_id}:")) else { return Err(fail(2, "Crystal transaction journal identity mismatch")) };
    let invalid = || fail(2, "pending Crystal transaction journal is invalid");
    let (version, hash) = suffix.split_once(':').ok_or_else(invalid)?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) || !is_hex64(hash) {
        return Err(invalid());
    }
    version.parse::<f64>().ok().filter(|v| *v >= 1.0 && *v <= MAX_SAFE).map(|v| v as u64).ok_or_else(invalid)
}

/// 원본 `validateCrystalJournalRecord`.
fn validate_journal(value: &Value, ctx: &Ctx) -> Res<Map<String, Value>> {
    let invalid = || fail(2, "pending Crystal transaction journal is invalid");
    let o = value.as_object().ok_or_else(invalid)?;
    let Some(id) = o.get("mutation_id").and_then(Value::as_str).filter(|_| o.get("version").and_then(Value::as_f64) == Some(1.0)) else { return Err(invalid()) };
    parse_mutation_id(id, ctx.session_id)?;
    if !matches!(o.get("status").and_then(Value::as_str), Some("pending" | "committed")) {
        return Err(invalid());
    }
    let paths = o.get("paths").and_then(Value::as_array).filter(|p| p.len() == 3);
    let steps = o.get("steps").and_then(Value::as_array).filter(|s| s.iter().all(Value::is_string));
    let (Some(paths), Some(steps)) = (paths, steps) else { return Err(invalid()) };
    if !o.get("created_at").is_some_and(Value::is_string) || !o.get("updated_at").is_some_and(Value::is_string) {
        return Err(invalid());
    }
    let Some(spec) = paths[0].as_str().filter(|_| paths[1].is_string() && paths[2].is_string() && same_identity(paths.get(1), &ctx.index) && same_identity(paths.get(2), &ctx.state_path)) else {
        return Err(fail(2, "pending Crystal transaction journal identity mismatch"));
    };
    ctx.canonical(spec)?;
    let steps: Vec<&str> = steps.iter().filter_map(Value::as_str).collect();
    let mut unique = steps.clone();
    unique.sort();
    unique.dedup();
    let has = |s: &str| steps.contains(&s);
    if unique.len() != steps.len() || steps.iter().any(|s| !matches!(*s, "artifact" | "index" | "state")) || (has("index") && !has("artifact")) || (has("state") && (!has("artifact") || !has("index"))) {
        return Err(fail(2, "pending Crystal transaction journal steps are invalid"));
    }
    if let Some(h) = o.get("artifact_sha256")
        && h.as_str().is_none_or(|s| !is_hex64(s))
    {
        return Err(fail(2, "pending Crystal transaction journal hash is invalid"));
    }
    Ok(o.clone())
}

fn parse_journal_bytes(bytes: Vec<u8>) -> Res<Value> {
    let text = utf8(bytes, "Crystal transaction journal")?;
    serde_json::from_str(&text).map_err(|_| fail(2, "pending Crystal transaction journal is corrupt"))
}

/// 원본 `readCrystalJournal`.
fn read_journal(ctx: &Ctx, mutation_id: &str) -> Res<Option<Map<String, Value>>> {
    let Some(bytes) = read_bounded(&ctx.journal_path(mutation_id), MAX_JOURNAL_BYTES, "Crystal transaction journal", true)? else { return Ok(None) };
    validate_journal(&parse_journal_bytes(bytes)?, ctx).map(Some)
}

/// 원본 `beginWorkflowTransactionJournal`(있으면 그대로 둔다).
fn begin_journal(ctx: &Ctx, mutation_id: &str, paths: [&Path; 3]) -> Res<()> {
    let path = ctx.journal_path(mutation_id);
    let now = now_iso();
    let doc = json!({"version": 1, "mutation_id": mutation_id, "status": "pending", "created_at": now, "updated_at": now, "paths": paths.iter().map(|p| display(p)).collect::<Vec<_>>(), "steps": []});
    let io = |e: std::io::Error| fail(1, e.to_string());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut f) => f.write_all(pretty(&doc).as_bytes()).map_err(io),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io(e)),
    }
}

/// 원본 `updateWorkflowTransactionJournal`.
fn update_journal(ctx: &Ctx, mutation_id: &str, patch: &[(&str, Value)]) -> Res<()> {
    let path = ctx.journal_path(mutation_id);
    let mut current = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for (k, v) in patch {
        current.insert((*k).to_string(), v.clone());
    }
    current.insert("updated_at".into(), json!(now_iso()));
    di_spec::write_text_atomic(&path, &pretty(&Value::Object(current)))
}

/// 원본 `completeWorkflowTransactionJournal`.
fn complete_journal(ctx: &Ctx, mutation_id: &str) -> Res<()> {
    update_journal(ctx, mutation_id, &[("status", json!("committed"))])?;
    let _ = fs::remove_file(ctx.journal_path(mutation_id));
    Ok(())
}

/// 원본 `verifyPriorPendingCrystalJournals`: 다른 게시의 멈춘 기록은 검증해 닫고, 지금 게시의 기록은 돌려준다.
fn verify_pending(ctx: &Ctx, existing: &Map<String, Value>, current_id: Option<&str>, current: Option<(u64, &str, &Path)>) -> Res<Option<Map<String, Value>>> {
    let dir = ctx.store.state_dir().join("transactions");
    let mut names: Vec<String> = match fs::read_dir(&dir) {
        Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".json")).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(fail(2, "Crystal transaction journal discovery failed")),
    };
    names.sort();
    if names.len() > 128 {
        return Err(fail(2, "Crystal transaction journal discovery exceeded the bounded limit"));
    }
    let catalog = ctx.catalog()?;
    let mut found: Option<Map<String, Value>> = None;
    let mut alias: Option<Map<String, Value>> = None;
    let prefix = format!("crystal:{}:", ctx.session_id);
    for name in names {
        let Some(bytes) = read_bounded(&dir.join(&name), MAX_JOURNAL_BYTES, "Crystal transaction journal", false)? else { continue };
        let parsed = parse_journal_bytes(bytes)?;
        let Some(id) = parsed.as_object().and_then(|o| o.get("mutation_id")).and_then(Value::as_str) else { return Err(fail(2, "pending Crystal transaction journal is invalid")) };
        if !id.starts_with(&prefix) {
            continue;
        }
        let journal = validate_journal(&parsed, ctx)?;
        if journal.get("status").and_then(Value::as_str) != Some("pending") {
            continue;
        }
        let id = id.to_string();
        if Some(id.as_str()) == current_id {
            found = Some(journal);
            continue;
        }
        let recorded = journal["paths"][0].as_str().unwrap_or_default().to_string();
        if let Some((version, slug, spec_path)) = current
            && id == mutation_id(ctx.session_id, version, slug, &recorded)
            && same_identity(Some(&json!(recorded)), spec_path)
        {
            if alias.is_some() {
                return Err(fail(2, "pending Crystal transaction journal identity is ambiguous"));
            }
            alias = Some(journal);
            continue;
        }
        let canonical = ctx.canonical(&recorded)?;
        let rows = rows_for(&catalog, &canonical);
        let mut expected = journal.get("artifact_sha256").and_then(Value::as_str).map(str::to_string);
        for row in &rows {
            let sha = row.value["sha256"].as_str().unwrap_or_default();
            if expected.as_deref().is_some_and(|e| e != sha) {
                return Err(fail(2, "pending Crystal transaction hash mismatch"));
            }
            expected = Some(sha.to_string());
        }
        let existing_spec = existing.get("spec_path").and_then(Value::as_str).map(|p| ctx.canonical(p).unwrap_or_else(|_| normalize(Path::new(p))));
        let existing_hash = existing.get("spec_sha256").and_then(Value::as_str);
        if existing_spec.as_ref() == Some(&canonical) {
            if let (Some(e), Some(h)) = (&expected, existing_hash)
                && e != h
            {
                return Err(fail(2, "pending Crystal transaction hash mismatch"));
            }
            expected = existing_hash.map(str::to_string).or(expected);
        }
        let Some(expected) = expected else { return Err(fail(2, "pending Crystal transaction cannot be authenticated")) };
        let artifact = read_bounded(&canonical, MAX_ARTIFACT_BYTES, "pending Crystal artifact", false)?;
        if artifact.is_none_or(|a| sha256_hex(&a) != expected) {
            return Err(fail(2, "pending Crystal artifact verification failed"));
        }
        if !rows.iter().any(|r| r.value["sha256"].as_str() == Some(expected.as_str())) {
            return Err(fail(2, "pending Crystal index verification failed"));
        }
        if existing_spec.as_ref() != Some(&canonical) || existing_hash != Some(expected.as_str()) {
            return Err(fail(2, "pending Crystal state verification failed"));
        }
        complete_journal(ctx, &id)?;
    }
    if found.is_some() && alias.is_some() {
        return Err(fail(2, "pending Crystal transaction journal identity is ambiguous"));
    }
    Ok(found.or(alias))
}

fn summary(crystal: &Value, spec_path: Option<&str>, state_path: &Path, as_json: bool) -> String {
    if as_json {
        let mut m = Map::new();
        m.insert("skill".into(), json!(SKILL));
        m.insert("mode".into(), json!("crystallize"));
        m.insert("crystal".into(), crystal.clone());
        if let Some(p) = spec_path {
            m.insert("spec_path".into(), json!(p));
        }
        m.insert("state_path".into(), json!(display(state_path)));
        return format!("{}\n", Value::Object(m));
    }
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    format!(
        "Crystal v{} created\nReadiness: {}\nExecution approval: none\nspec_path={}\n",
        text(&crystal["spec_version"]),
        text(&crystal["lifecycle"]),
        spec_path.unwrap_or("undefined")
    )
}

/// 원본 `handleCrystallizeUnlocked`.
#[allow(clippy::too_many_lines)]
fn handle_unlocked(args: &[String], store: &Store, invocation_cwd: &Path, input: Map<String, Value>, session_file_env: Option<&str>) -> Res<String> {
    let cwd = store.cwd.as_path();
    let state_path = store.mode_path(SKILL);
    let read = read_existing(&state_path);
    let valid = matches!(read, Existing::Valid(_));
    let existing = match read {
        Existing::Corrupt(e) => return Err(fail(2, format!("existing deep-interview state is corrupt or tampered ({e})"))),
        Existing::Valid(m) => {
            di_seed::assert_no_future(&m, "crystallize state")?;
            di_stage::normalize(&m)
        }
        Existing::Absent => di_stage::normalize(&Map::new()),
    };
    if valid && existing.get("active") == Some(&Value::Bool(false)) {
        return Err(fail(2, "cannot crystallize an inactive deep-interview state"));
    }
    let inner = existing.get("state").and_then(Value::as_object).cloned().unwrap_or_default();
    let stored = inner.get("crystal").cloned();
    if let Some(stored) = &stored {
        parse_stored(stored)?;
        if valid && maint::integrity_mismatch(&state_path).is_some() {
            return Err(fail(2, "stored Crystal state integrity verification failed"));
        }
    }
    if let Some(supplied) = input.get("prior") {
        let Some(stored) = &stored else { return Err(fail(2, "supplied prior crystal requires canonical stored crystal provenance")) };
        if json_text(supplied) != json_text(stored) {
            return Err(fail(2, "supplied prior crystal does not match canonical stored crystal"));
        }
    }
    let live = live_snapshot(cwd, &store.session_id, invocation_cwd, session_file_env)?;
    let current_revision = input.get("current_revision").and_then(Value::as_f64);
    if current_revision != Some(live.revision as f64) {
        return Err(fail(2, "conversation snapshot is stale against the live session transcript"));
    }
    let snapshot = parse_snapshot(input.get("snapshot"), "crystallize snapshot")?;
    if Some(snapshot.revision as f64) != current_revision {
        return Err(fail(2, "conversation snapshot is stale"));
    }
    if snapshot.end + 1 != live.messages.len() as u64 {
        return Err(fail(2, "crystallize snapshot must cover the live transcript tail"));
    }
    if live.messages[snapshot.start as usize..=snapshot.end as usize] != snapshot.messages[..] {
        return Err(fail(2, "conversation snapshot does not match the live session transcript"));
    }
    let existing_spec = existing.get("spec_path").and_then(Value::as_str).map(str::to_string);
    let existing_hash = existing.get("spec_sha256").and_then(Value::as_str).map(str::to_string);
    let specs_root = store.state_dir().parent().unwrap_or(cwd).join("specs");
    let ctx = Ctx { store, session_id: &store.session_id, index: specs_root.join("deep-interview-index.jsonl"), specs_root, state_path: state_path.clone() };
    let prior_source = stored.as_ref().map(|s| verify_source(s, &live)).transpose()?;
    if existing_spec.is_some() != existing_hash.is_some() {
        return Err(fail(2, "existing Crystal publication identity is incomplete"));
    }
    let lifecycle_of = |c: &Value| c.get("lifecycle").and_then(Value::as_str).map(str::to_string);
    if let (Some(spec), Some(hash)) = (&existing_spec, &existing_hash) {
        let ready = stored.as_ref().filter(|c| lifecycle_of(c).as_deref() == Some("ready"));
        verify_published(&ctx, spec, hash, ready)?;
    }
    let slug = js_trim(flag_value(args, "--slug").unwrap_or_default()).to_string();
    if let (Some(prior), Some(source)) = (&stored, &prior_source)
        && source.revision == snapshot.revision
        && source.digest == snapshot.digest
    {
        if source.start != snapshot.start || source.end != snapshot.end || source.messages != snapshot.messages {
            return Err(fail(2, "stored Crystal source evidence does not match the replay snapshot"));
        }
        if lifecycle_of(prior).as_deref() != Some("ready") {
            return Err(fail(2, "conversation snapshot was already crystallized"));
        }
        let (Some(spec), Some(_)) = (&existing_spec, &existing_hash) else { return Err(fail(2, "stored Crystal publication identity is incomplete")) };
        let name = Path::new(spec).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let named = name.strip_prefix("deep-interview-").and_then(|rest| rest.strip_suffix(".md")).and_then(|rest| rest.rsplit_once("-v")).filter(|(_, v)| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
        if named.is_none_or(|(s, _)| s != slug) {
            return Err(fail(2, "conversation snapshot was already crystallized under another slug"));
        }
        let version = core::safe_u64(prior.get("spec_version")).unwrap_or(0);
        let id = mutation_id(&store.session_id, version, &slug, spec);
        if let Some(pending) = verify_pending(&ctx, &existing, Some(&id), None)? {
            let expected = [PathBuf::from(spec), ctx.index.clone(), state_path.clone()];
            let paths = pending.get("paths").and_then(Value::as_array).cloned().unwrap_or_default();
            if paths.iter().enumerate().any(|(i, p)| !same_identity(Some(p), &expected[i.min(2)])) {
                return Err(fail(2, "Crystal promotion journal identity mismatch"));
            }
            complete_journal(&ctx, &id)?;
        }
        let phase = existing.get("current_phase").and_then(Value::as_str).unwrap_or("handoff").to_string();
        let mut hud = existing.clone();
        hud.insert("spec_status".into(), json!("persisted"));
        di_seed::sync_hud(store, &hud, &phase);
        di_seed::touch_activity(store, &state_path);
        return Ok(summary(prior, Some(spec), &state_path, has_flag(args, "--json")));
    }
    if prior_source.as_ref().is_some_and(|s| snapshot.revision <= s.revision) {
        return Err(fail(2, "conversation snapshot is stale against the stored Crystal"));
    }
    if stored.is_none() && (live.messages.len() > MAX_MESSAGES || snapshot.start != 0) {
        return Err(fail(
            2,
            format!("first Crystal must cover the full authenticated transcript from index 0 (maximum {MAX_MESSAGES} messages); continue the ordinary interview flow instead of dropping earlier messages"),
        ));
    }
    let mut payload = input.clone();
    payload.shift_remove("prior");
    if let Some(stored) = &stored {
        payload.insert("prior".into(), stored.clone());
    }
    // 원본 `crystallizeDeepInterview`의 오류는 일반 `Error`라 종료 1이다.
    let crystal = core::crystallize(&Value::Object(payload)).map_err(|e| fail(1, e))?;
    assert_safe_component(&slug, "slug")?;
    let version = core::safe_u64(crystal.get("spec_version")).unwrap_or(1);
    let ready = lifecycle_of(&crystal).as_deref() == Some("ready");
    let spec_path = ready.then(|| ctx.specs_root.join(format!("deep-interview-{slug}-v{version}.md")));
    let now = now_iso();
    let content = spec_path.as_ref().map(|_| core::crystal_markdown(&crystal));
    if content.as_ref().is_some_and(|c| c.chars().count() > MAX_STRUCTURED) {
        return Err(fail(2, "crystallized specification exceeds the structured response limit"));
    }
    let spec_hash = content.as_ref().map(|c| sha256_hex(c.as_bytes()));
    let spec_text = spec_path.as_ref().map(|p| display(p));
    let derived = spec_text.as_ref().map(|p| mutation_id(&store.session_id, version, &slug, p));
    let current_pub = spec_path.as_ref().map(|p| (version, slug.as_str(), p.as_path()));
    let current_journal = verify_pending(&ctx, &existing, derived.as_deref(), current_pub)?;
    let mutation = match (&derived, &current_journal) {
        (Some(_), Some(j)) => j.get("mutation_id").and_then(Value::as_str).map(str::to_string),
        _ => derived.clone(),
    };
    let catalog = ctx.catalog()?;
    let again = live_snapshot(cwd, &store.session_id, invocation_cwd, session_file_env)?;
    if again.revision != live.revision || again.messages != live.messages {
        return Err(fail(2, "conversation snapshot changed before Crystal publication"));
    }
    if let (Some(spec), Some(content), Some(hash), Some(id)) = (&spec_path, &content, &spec_hash, &mutation) {
        begin_journal(&ctx, id, [spec, &ctx.index, &state_path])?;
        let journal = match current_journal {
            Some(j) => Some(j),
            None => read_journal(&ctx, id)?,
        };
        if journal.as_ref().is_some_and(|j| j.get("status").and_then(Value::as_str) != Some("pending")) {
            return Err(fail(2, "Crystal promotion journal is already committed"));
        }
        if journal.as_ref().is_some_and(|j| !same_identity(j["paths"].get(0), spec)) {
            return Err(fail(2, "Crystal promotion journal identity mismatch"));
        }
        if journal.as_ref().and_then(|j| j.get("artifact_sha256")).is_some_and(|h| h.as_str() != Some(hash.as_str())) {
            return Err(fail(2, "Crystal promotion journal hash mismatch"));
        }
        let steps: Vec<String> = journal.as_ref().and_then(|j| j.get("steps")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let mut artifact_ready = false;
        if let Some(bytes) = read_bounded(spec, MAX_ARTIFACT_BYTES, "Crystal artifact", true)? {
            if sha256_hex(&bytes) != *hash {
                return Err(fail(2, "existing Crystal artifact conflicts with the requested promotion"));
            }
            artifact_ready = true;
        } else if steps.iter().any(|s| s == "artifact") {
            return Err(fail(2, "pending Crystal artifact verification failed"));
        }
        if !artifact_ready {
            di_spec::write_text_atomic(spec, content)?;
            let audit_id = uuid::Uuid::new_v4().to_string();
            store.audit_line(AuditLine { skill: Some(SKILL), category: "artifact", verb: "write", owner: "gjc-runtime", mutation_id: &audit_id, extra: Map::new(), forced: false, paths: std::slice::from_ref(spec) });
        }
        update_journal(&ctx, id, &[("steps", json!(["artifact"])), ("artifact_sha256", json!(hash))])?;
        let indexed = rows_for(&catalog, spec).iter().any(|r| r.value["sha256"].as_str() == Some(hash.as_str()));
        if steps.iter().any(|s| s == "index") && !indexed {
            return Err(fail(2, "pending Crystal index verification failed"));
        }
        if !indexed {
            let row = json!({"slug": slug, "stage": "final", "path": display(spec), "created_at": now, "sha256": hash});
            let protected: Vec<PathBuf> = existing_spec.iter().map(PathBuf::from).collect();
            di_spec::append_index_row(store, &ctx.specs_root, &ctx.index, row, &protected)?;
        }
        update_journal(&ctx, id, &[("steps", json!(["artifact", "index"])), ("artifact_sha256", json!(hash))])?;
    }
    let mut state = inner;
    state.insert("crystal".into(), crystal.clone());
    state.insert("execution_approval".into(), json!("not-approved"));
    state.shift_remove("execution_approval_receipt");
    let phase = if ready { "handoff" } else { "interviewing" };
    let mut envelope = existing;
    envelope.insert("active".into(), json!(true));
    envelope.insert("current_phase".into(), json!(phase));
    envelope.insert("skill".into(), json!(SKILL));
    envelope.insert("version".into(), json!(2));
    envelope.insert("session_id".into(), json!(store.session_id));
    if let (Some(spec), Some(hash)) = (&spec_text, &spec_hash) {
        envelope.insert("spec_slug".into(), json!(slug));
        envelope.insert("spec_path".into(), json!(spec));
        envelope.insert("spec_stage".into(), json!("final"));
        envelope.insert("spec_sha256".into(), json!(hash));
        envelope.insert("spec_persisted_at".into(), json!(now));
    }
    envelope.insert("state".into(), Value::Object(state));
    envelope.insert("updated_at".into(), json!(now));
    if spec_path.is_none() {
        for key in ["spec_slug", "spec_path", "spec_stage", "spec_sha256", "spec_persisted_at"] {
            envelope.shift_remove(key);
        }
    }
    ralplan_write::note_invalid_transition(store, SKILL, &envelope);
    let receipt_id = format!("{SKILL}:{now}");
    let spec = ReceiptSpec { owner: "gjc-runtime", command: "gjc deep-interview crystallize", mutation_id: &receipt_id, now: &now, forced: None };
    store.write_mode(SKILL, envelope.clone(), &spec).map_err(|e| fail(1, e))?;
    store.audit(Some(SKILL), "write", "gjc-runtime", false, std::slice::from_ref(&state_path));
    if let (Some(_), Some(hash), Some(id)) = (&spec_path, &spec_hash, &mutation) {
        update_journal(&ctx, id, &[("steps", json!(["artifact", "index", "state"])), ("artifact_sha256", json!(hash))])?;
    }
    di_seed::touch_activity(store, &state_path);
    let mut hud = envelope;
    hud.insert("spec_status".into(), json!(if spec_path.is_some() { "persisted" } else { "not_persisted" }));
    di_seed::sync_hud(store, &hud, phase);
    if let (Some(_), Some(id)) = (&spec_path, &mutation) {
        complete_journal(&ctx, id)?;
    }
    Ok(summary(&crystal, spec_text.as_deref(), &state_path, has_flag(args, "--json")))
}

/// 원본 `handleCrystallize`.
fn handle(args: &[String], cwd: &Path, invocation_cwd: &Path, env_session: Option<&str>, session_file_env: Option<&str>) -> Res<String> {
    assert_args(args)?;
    let input = read_input(flag_value(args, "--input"), cwd)?;
    let session_id = resolve_session(args, input.get("session_id"), env_session)?;
    assert_safe_component(&session_id, "session-id")?;
    let store = Store::new(cwd, &session_id);
    let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
    handle_unlocked(args, &store, invocation_cwd, input, session_file_env)
}

/// `gjcn deep-interview --crystallize …`. 상태 뿌리는 `cwd`의 실제 경로이고, 상대 경로(`--input @…`·`GJC_SESSION_FILE`)는 부른 폴더 기준이다.
pub fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    let invocation = normalize(&std::env::current_dir().unwrap_or_default().join(cwd));
    let args = anchor_input_args(args, &invocation);
    let root = fs::canonicalize(&invocation).unwrap_or_else(|_| invocation.clone());
    let session_file = std::env::var("GJC_SESSION_FILE").ok();
    match handle(&args, &root, &invocation, env_session, session_file.as_deref()) {
        Ok(stdout) => CliOutcome::ok(stdout),
        Err(f) => CliOutcome::fail_with(f.code, f.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        transcript: PathBuf,
    }

    fn fixture(user_texts: &[&str]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let transcript = root.join(".gjc/sessions/t.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let mut lines = vec![json!({"type": "session", "version": 3, "id": "s1", "cwd": display(&root), "timestamp": "2026-01-01T00:00:00.000Z"})];
        let mut parent = Value::Null;
        for (i, text) in user_texts.iter().enumerate() {
            let id = format!("e{i}");
            lines.push(json!({"type": "message", "id": id, "parentId": parent, "message": {"role": "user", "content": [{"type": "text", "text": text}]}}));
            parent = json!(id);
        }
        fs::write(&transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        Fixture { _dir: dir, root, transcript }
    }

    fn snapshot_json(texts: &[&str]) -> Value {
        let messages: Vec<Message> = texts.iter().enumerate().map(|(i, t)| Message { index: i as u64, role: "user".into(), content: t.to_string() }).collect();
        let n = messages.len() as u64;
        json!({"revision": n, "start": 0, "end": n - 1, "digest": core::snapshot_digest(n, 0, n - 1, &messages), "messages": messages.iter().map(Message::to_value).collect::<Vec<_>>()})
    }

    fn call(f: &Fixture, input: &Value, extra: &[&str]) -> Res<String> {
        let mut args: Vec<String> = ["--crystallize", "--slug", "demo", "--session-id", "s1", "--input"].iter().map(|s| s.to_string()).collect();
        args.push(input.to_string());
        args.extend(extra.iter().map(|s| s.to_string()));
        let file = display(&f.transcript);
        handle(&args, &f.root, &f.root, None, Some(&file))
    }

    #[test]
    fn 준비된_결정은_판_번호_명세로_게시한다() {
        let f = fixture(&["Build a CLI tool in Rust."]);
        let input = json!({"snapshot": snapshot_json(&["Build a CLI tool in Rust."]), "current_revision": 1, "items": [{"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Rust.", "anchor": {"message_index": 0, "quote": "Build a CLI tool in Rust."}}]});
        let out = call(&f, &input, &[]).unwrap_or_else(|e| panic!("{}", e.message));
        let spec = f.root.join(".gjc/_session-s1/specs/deep-interview-demo-v1.md");
        assert_eq!(out, format!("Crystal v1 created\nReadiness: ready\nExecution approval: none\nspec_path={}\n", display(&spec)));
        assert!(fs::read_to_string(&spec).unwrap().starts_with("# Deep Interview Crystal v1\n"));
        let state: Value = serde_json::from_str(&fs::read_to_string(f.root.join(".gjc/_session-s1/state/deep-interview-state.json")).unwrap()).unwrap();
        assert_eq!(state["current_phase"], "handoff");
        assert_eq!(state["state"]["crystal"]["lifecycle"], "ready");
        assert!(!f.root.join(".gjc/_session-s1/state/transactions").read_dir().unwrap().any(|_| true), "거래 기록은 끝나면 지운다");
        // 같은 스냅숏을 다시 내면 저장된 결정을 그대로 돌려준다.
        assert_eq!(call(&f, &input, &[]).unwrap_or_else(|e| panic!("{}", e.message)), out);
        let other = {
            let mut args: Vec<String> = ["--crystallize", "--slug", "other", "--session-id", "s1", "--input"].iter().map(|s| s.to_string()).collect();
            args.push(input.to_string());
            handle(&args, &f.root, &f.root, None, Some(&display(&f.transcript))).err().unwrap().message
        };
        assert_eq!(other, "conversation snapshot was already crystallized under another slug");
    }

    #[test]
    fn 기록과_다른_스냅숏은_거절한다() {
        let f = fixture(&["Build a CLI tool in Rust."]);
        let input = json!({"snapshot": snapshot_json(&["Build a CLI tool in Go."]), "current_revision": 1, "items": []});
        assert_eq!(call(&f, &input, &[]).err().unwrap().message, "conversation snapshot does not match the live session transcript");
        let input = json!({"snapshot": snapshot_json(&["Build a CLI tool in Rust."]), "current_revision": 2, "items": []});
        assert_eq!(call(&f, &input, &[]).err().unwrap().message, "conversation snapshot is stale against the live session transcript");
        let bad = call(&f, &json!({}), &["--bogus"]).err().unwrap();
        assert_eq!((bad.code, bad.message.as_str()), (2, "unsupported crystallize argument: --bogus"));
    }

    #[test]
    fn 프로젝트_밖_기록은_근거가_아니다() {
        let f = fixture(&["Build a CLI tool in Rust."]);
        let outside = f.root.join("t.jsonl");
        fs::copy(&f.transcript, &outside).unwrap();
        let mut args: Vec<String> = ["--crystallize", "--slug", "demo", "--session-id", "s1", "--input", "{}"].iter().map(|s| s.to_string()).collect();
        args.truncate(7);
        let e = handle(&args, &f.root, &f.root, None, Some("t.jsonl")).err().unwrap();
        assert_eq!(e.message, "GJC_SESSION_FILE is not a managed canonical session transcript");
    }
}

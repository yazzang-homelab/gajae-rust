//! 수명 주기 원장. 원본 `sdk/broker/lifecycle-ledger.ts`(`LifecycleLedger`)·`lifecycle-codec.ts`·`state-version.ts`와 같은 파일(`<agentDir>/sdk/lifecycle-ledger.jsonl`)·
//! 같은 줄 모양(행 하나가 `JSON.stringify(entry)` + `\n`)을 쓴다. 키 순서는 원본 객체의 삽입 순서를 그대로 지킨다(`serde_json` `preserve_order`).
//!
//! 멱등성 열쇠마다 한 신원(identity)이 있고, 신원의 이력은 `accepted → (effect_started|awaiting_ready)* → terminal_ok|terminal_error|terminal_uncertain`이다.
//! 끝난 결과(`response`)는 지워지지 않고 같은 열쇠로 다시 오면 그대로 재생된다. 브로커가 다시 떠도 같은 파일에서 복구하며, 효과가 시작됐는데 끝이
//! 적히지 않은 행은 재시도하지 않고 `terminal_uncertain`으로 닫는다(원본 `#open` 끝부분).
//!
//! 옮긴 것: 열기(엄격 UTF-8 디코드, 상태 버전 울타리, 줄·행·바이트 한도, 손상 줄 격리와 합성 `terminal_uncertain`, 끊긴 꼬리 봉인), `begin`, `transition`
//! (다이제스트 계산 포함), `readTerminal`, 조회(`findByOperationKey`·`findAnyByOperationKey`), 압축·축출(`#compact`), `hasLegacyIdentity`의 기본형.
//! 옮기지 않은 것: v3 이전 신원의 이주(`migrateIdentity`; 이 구현은 v3 행을 쓴 적이 없다), 스폰 앵커 증명 파일(`session.spawn`은 범위 밖), 삭제 정리
//! 영수증 찾기(`findCleanupPending*` — `cleanup_pending`을 내는 다단계 삭제 정리는 옮기지 않았다).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::now_ms;

/// 원본 `SDK_STATE_VERSION`.
pub const STATE_VERSION: u64 = 1;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const MAX_CORRUPT_BYTES: usize = 8 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 64;
const MAX_JSON_FIELDS: usize = 1024;
const QUARANTINE_TRUNCATION_MARKER: &str = "\n[gjc: quarantined row truncated at the corrupt-ledger cap]";

pub type Entry = Map<String, Value>;

pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `canonicalJson`: 키를 UTF-16 코드 단위 순으로 정렬한 JSON(정의되지 않은 값은 빠진다).
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => format!("[{}]", items.iter().map(canonical_json).collect::<Vec<_>>().join(",")),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            format!("{{{}}}", keys.iter().map(|k| format!("{}:{}", Value::String((*k).clone()), canonical_json(&map[*k]))).collect::<Vec<_>>().join(","))
        }
        Value::Number(n) => match n.as_f64() {
            // JS는 정수값 실수를 `1`로 찍는다.
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i128),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// 원본 `isBoundedLedgerJson`.
fn bounded(value: &Value, depth: usize, fields: &mut usize) -> bool {
    if depth > MAX_JSON_DEPTH {
        return false;
    }
    match value {
        Value::Array(items) => items.len() <= MAX_JSON_FIELDS && items.iter().all(|v| bounded(v, depth + 1, fields)),
        Value::Object(map) => {
            *fields += map.len();
            *fields <= MAX_JSON_FIELDS && map.values().all(|v| bounded(v, depth + 1, fields))
        }
        _ => true,
    }
}

fn is_state(state: &str) -> bool {
    matches!(state, "accepted" | "effect_started" | "awaiting_ready" | "terminal_ok" | "terminal_error" | "terminal_uncertain")
}
fn state_of(entry: &Entry) -> &str {
    entry.get("state").and_then(Value::as_str).unwrap_or("")
}
fn is_terminal(state: &str) -> bool {
    state == "terminal_ok" || state == "terminal_error"
}
fn is_final(state: &str) -> bool {
    is_terminal(state) || state == "terminal_uncertain"
}
fn text<'a>(entry: &'a Entry, key: &str) -> Option<&'a str> {
    entry.get(key).and_then(Value::as_str)
}

/// 원본 `isLifecycleLedgerEntry`.
pub fn is_entry(value: &Value) -> bool {
    let Some(entry) = value.as_object() else { return false };
    if !bounded(value, 0, &mut 0) {
        return false;
    }
    let ts_ok = entry.get("ts").and_then(Value::as_f64).is_some_and(|t| t.fract() == 0.0 && t.abs() <= 9_007_199_254_740_991.0);
    entry.get("version").and_then(Value::as_u64) == Some(STATE_VERSION)
        && text(entry, "identity").is_some_and(|s| !s.is_empty())
        && text(entry, "requestHash").is_some_and(|s| !s.is_empty())
        && is_state(state_of(entry))
        && ts_ok
        && entry.get("operationKey").is_none_or(Value::is_string)
        && entry.get("spawnAnchor").is_none_or(|v| v == &Value::Bool(true))
        && entry.get("fingerprint").is_none_or(Value::is_string)
}

fn canonical_cleanup_session_id(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let mut chars = v.chars();
        v.len() <= 128 && chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    })
}

/// 원본 `pendingCleanupSessionId`.
pub fn pending_cleanup_session_id(response: Option<&Value>) -> Option<String> {
    let id = response?.get("error")?.get("cleanup")?.get("sessionId")?.as_str()?;
    canonical_cleanup_session_id(Some(id)).then(|| id.to_string())
}

/// 원본 `hasUnsettledCleanup`(#8144): `lifecycleFiles`가 모두 `completed: true`이고 `uncertainRetirement`가 없으면
/// 정리가 이미 끝난 영수증이므로 축출 대상이 된다. `lifecycleFiles`가 없는 삭제 단계 영수증은 미결로 유지한다.
pub fn has_unsettled_cleanup(response: Option<&Value>) -> bool {
    if pending_cleanup_session_id(response).is_none() {
        return false;
    }
    let Some(cleanup) = response.and_then(|r| r.pointer("/error/cleanup")).and_then(Value::as_object) else {
        return false;
    };
    if cleanup.get("uncertainRetirement").is_some_and(|v| !v.is_null()) {
        return true;
    }
    let Some(files) = cleanup.get("lifecycleFiles").and_then(Value::as_array) else {
        return true;
    };
    if files.is_empty() {
        return true;
    }
    !files.iter().all(|f| f.get("completed") == Some(&Value::Bool(true)))
}

/// 원본 `PRE_EFFECT_REFUSAL_CODES`(#7756): unkeyed 레거시 행에서 효과 시작 전 거절임이 증명되는 오류 코드 집합.
const PRE_EFFECT_REFUSAL_CODES: [&str; 2] = ["model_profile_registry_error", "unknown_model_profile"];
const PRE_EFFECT_REFUSAL_ROW_FIELDS: [&str; 7] = ["version", "identity", "requestHash", "state", "ts", "response", "responseDigest"];
const PRE_EFFECT_REFUSAL_ERROR_FIELDS: [&str; 3] = ["code", "message", "details"];
const EFFECT_WITNESS_STATES: [&str; 3] = ["effect_started", "awaiting_ready", "terminal_uncertain"];

/// 원본 `isPreEffectRefusalResponse`(#7756).
pub fn is_pre_effect_refusal_response(value: Option<&Value>) -> bool {
    let Some(response) = value.and_then(Value::as_object) else { return false };
    if response.get("ok") != Some(&Value::Bool(false)) {
        return false;
    }
    if !response.keys().all(|k| matches!(k.as_str(), "ok" | "error")) {
        return false;
    }
    let Some(error) = response.get("error").and_then(Value::as_object) else { return false };
    if !error.keys().all(|k| PRE_EFFECT_REFUSAL_ERROR_FIELDS.contains(&k.as_str())) {
        return false;
    }
    error.get("code").and_then(Value::as_str).is_some_and(|c| PRE_EFFECT_REFUSAL_CODES.contains(&c))
}

fn is_proven_pre_effect_refusal(entries: &[Entry], latest: &Entry) -> bool {
    if state_of(latest) != "terminal_error" {
        return false;
    }
    if !latest.keys().all(|k| PRE_EFFECT_REFUSAL_ROW_FIELDS.contains(&k.as_str())) {
        return false;
    }
    if !is_pre_effect_refusal_response(latest.get("response")) {
        return false;
    }
    let Some(id) = text(latest, "identity") else { return false };
    !entries.iter().any(|e| text(e, "identity") == Some(id) && EFFECT_WITNESS_STATES.contains(&state_of(e)))
}

/// 원본 bounded regular-file descriptor reader(#7955, `spawn-anchor-attestation.json` 등):
/// `O_NOFOLLOW | O_NONBLOCK`으로 일반 파일만 열고, stat 크기와 +1 바이트 읽기로 동시 확장까지 차단한다.
pub fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io)?;
    let meta = handle.metadata().map_err(io)?;
    if !meta.is_file() {
        return Err("File target is not a regular file.".into());
    }
    if meta.len() as usize > max_bytes {
        return Err("File exceeds the maximum byte length.".into());
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes) + 1);
    Read::take(&mut handle, (max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() > max_bytes {
        return Err("File exceeded the maximum byte length during read.".into());
    }
    Ok(bytes)
}

fn cleanup_pending(entry: &Entry) -> bool {
    entry.get("response").is_some_and(|r| r.get("ok") == Some(&Value::Bool(false)) && r.pointer("/error/code").and_then(Value::as_str) == Some("cleanup_pending") && r.pointer("/error/cleanup").is_some())
}

/// 원본 `hasValidTerminalDigests`.
pub fn has_valid_terminal_digests(entry: &Entry) -> bool {
    let response = entry.get("response");
    let pending = cleanup_pending(entry);
    let state = state_of(entry);
    let digest_required = pending || ((is_terminal(state) || state == "terminal_uncertain") && (state != "terminal_uncertain" || response.is_some()));
    if pending {
        let cleanup_id = response.and_then(|r| r.pointer("/error/cleanup/sessionId")).and_then(Value::as_str);
        if !canonical_cleanup_session_id(text(entry, "intendedSessionId")) || cleanup_id != text(entry, "intendedSessionId") {
            return false;
        }
    }
    let expected = response.map(|r| {
        if pending {
            let mut wrapper = Map::new();
            wrapper.insert("intendedSessionId".into(), entry.get("intendedSessionId").cloned().unwrap_or(Value::Null));
            wrapper.insert("response".into(), r.clone());
            sha256_hex(&canonical_json(&Value::Object(wrapper)))
        } else {
            sha256_hex(&canonical_json(r))
        }
    });
    match entry.get("responseDigest") {
        Some(digest) => {
            if response.is_none() || digest.as_str() != expected.as_deref() {
                return false;
            }
        }
        None if digest_required => return false,
        None => {}
    }
    if entry.get("unresolvedCleanupResponse").is_some() || entry.get("unresolvedCleanupResponseDigest").is_some() {
        let (Some(unresolved), Some(digest)) = (entry.get("unresolvedCleanupResponse"), text(entry, "unresolvedCleanupResponseDigest")) else { return false };
        if unresolved.pointer("/error/cleanup/sessionId").and_then(Value::as_str) != text(entry, "intendedSessionId") {
            return false;
        }
        let mut wrapper = Map::new();
        wrapper.insert("intendedSessionId".into(), entry.get("intendedSessionId").cloned().unwrap_or(Value::Null));
        wrapper.insert("response".into(), unresolved.clone());
        if digest != sha256_hex(&canonical_json(&Value::Object(wrapper))) {
            return false;
        }
    }
    let Some(effects) = entry.get("durableEffects").and_then(Value::as_object) else { return true };
    let mut body = effects.clone();
    let Some(Value::String(digest)) = body.shift_remove("digest") else { return false };
    digest == sha256_hex(&canonical_json(&Value::Object(body)))
}

/// 원본 `#isValidHistoryContinuation`.
fn valid_continuation(previous: Option<&Entry>, next: &Entry) -> bool {
    let Some(previous) = previous else { return state_of(next) == "accepted" };
    if previous.get("requestHash") != next.get("requestHash") || is_terminal(state_of(previous)) {
        return false;
    }
    match state_of(previous) {
        "terminal_uncertain" => is_final(state_of(next)),
        "accepted" => true,
        _ => matches!(state_of(next), "effect_started" | "awaiting_ready") || is_final(state_of(next)),
    }
}

/// `begin`의 결과(원본 `BeginResult`).
pub enum Begin {
    New(Entry),
    Replay(Entry),
    IdempotencyConflict,
    TerminalUncertain(Entry),
    InProgress(Entry),
}

/// `readTerminal`의 결과(원본 `TerminalReadBack`).
pub enum ReadBack {
    Terminal(Entry),
    Absent,
    Rejected(&'static str),
}

/// `begin`이 새 행에 적는 메타데이터. 키 순서는 원본 `#begin`의 객체 리터럴 순서다.
#[derive(Default, Clone)]
pub struct Metadata {
    pub operation_key: Option<String>,
    pub fingerprint: Option<String>,
    pub intended_session_id: Option<String>,
    pub close_authority_bound: bool,
    /// `session.spawn`의 닻 행(원본 `spawnAnchor: true`): 권한 장부가 진짜 기록이고 원장은 그 거울이다.
    pub spawn_anchor: bool,
}

struct Inner {
    entries: Vec<Entry>,
    by_identity: Map<String, Value>,
    row_count: usize,
    byte_count: usize,
    warnings: Vec<String>,
}

pub struct Ledger {
    file: PathBuf,
    corrupt: PathBuf,
    inner: Mutex<Inner>,
}

fn io(error: std::io::Error) -> String {
    error.to_string()
}

/// 원본 `parseLifecycleJson`: 엄격 UTF-8(BOM 없음)만 받는다.
fn parse_line(line: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(line).map_err(|e| e.to_string())?;
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// 원본 `assertSupportedStateVersion`.
fn supported_version(file: &Path, value: &Value) -> Result<(), String> {
    for key in ["version", "stateVersion"] {
        if let Some(v) = value.get(key).and_then(Value::as_f64)
            && v.is_finite()
            && v > STATE_VERSION as f64
        {
            return Err(format!("Unsupported SDK state version {v} in {}; maximum supported version is {STATE_VERSION}.", file.display()));
        }
    }
    Ok(())
}

fn open_append(file: &Path) -> Result<fs::File, String> {
    let handle = OpenOptions::new().append(true).create(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(file).map_err(io)?;
    if !handle.metadata().map_err(io)?.is_file() {
        return Err("Lifecycle ledger write target is not a regular file.".into());
    }
    Ok(handle)
}

fn uncertain_from(entry: &Entry, trusted: bool) -> Entry {
    if trusted {
        let mut next = entry.clone();
        next.insert("state".into(), "terminal_uncertain".into());
        next.insert("ts".into(), now_ms().into());
        return next;
    }
    let mut next = Entry::new();
    next.insert("version".into(), STATE_VERSION.into());
    next.insert("identity".into(), entry.get("identity").cloned().unwrap_or(Value::Null));
    next.insert("requestHash".into(), entry.get("requestHash").cloned().unwrap_or(Value::Null));
    next.insert("state".into(), "terminal_uncertain".into());
    next.insert("ts".into(), now_ms().into());
    next
}

impl Ledger {
    pub fn path(agent_dir: &Path) -> PathBuf {
        agent_dir.join("sdk").join("lifecycle-ledger.jsonl")
    }

    /// 원본 `LifecycleLedger.open`.
    pub fn open(agent_dir: &Path) -> Result<Ledger, String> {
        let file = Self::path(agent_dir);
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).map_err(io)?;
        }
        let ledger = Ledger { corrupt: PathBuf::from(format!("{}.corrupt", file.display())), file, inner: Mutex::new(Inner { entries: Vec::new(), by_identity: Map::new(), row_count: 0, byte_count: 0, warnings: Vec::new() }) };
        ledger.reopen()?;
        Ok(ledger)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_source(&self) -> Result<Option<Vec<u8>>, String> {
        let mut handle = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&self.file) {
            Ok(h) => h,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(e)),
        };
        let meta = handle.metadata().map_err(io)?;
        if !meta.is_file() || meta.len() as usize > MAX_BYTES {
            self.quarantine_text("Lifecycle ledger exceeds the maximum file byte length.")?;
            return Err("Lifecycle ledger exceeds the maximum file byte length.".into());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
        handle.read_to_end(&mut bytes).map_err(io)?;
        Ok(Some(bytes))
    }

    fn quarantine_text(&self, reason: &str) -> Result<(), String> {
        self.quarantine(reason.as_bytes(), None)
    }

    /// 원본 `#quarantine`: 격리 사이드카에 줄을 덧붙인다. 한도를 넘기면 한 세대를 `.1`로 돌린다.
    fn quarantine(&self, line: &[u8], inner: Option<&mut Inner>) -> Result<(), String> {
        let truncated = line.len() > MAX_CORRUPT_BYTES;
        let retained = if truncated { &line[..MAX_CORRUPT_BYTES] } else { line };
        if let Ok(meta) = fs::symlink_metadata(&self.corrupt)
            && meta.is_file()
            && meta.len() as usize + retained.len() + 1 > MAX_CORRUPT_BYTES
        {
            fs::rename(&self.corrupt, format!("{}.1", self.corrupt.display())).map_err(io)?;
        }
        let mut handle = open_append(&self.corrupt)?;
        handle.write_all(retained).map_err(io)?;
        handle.write_all(if truncated { format!("{QUARANTINE_TRUNCATION_MARKER}\n") } else { "\n".to_string() }.as_bytes()).map_err(io)?;
        handle.sync_all().map_err(io)?;
        if let Some(inner) = inner {
            inner.warnings.push("Malformed lifecycle ledger entry quarantined".into());
        }
        Ok(())
    }

    /// 원본 `#open`: 파일을 다시 읽어 메모리 표를 세운다.
    fn reopen(&self) -> Result<(), String> {
        let mut state = Inner { entries: Vec::new(), by_identity: Map::new(), row_count: 0, byte_count: 0, warnings: Vec::new() };
        let mut invalid: HashSet<String> = HashSet::new();
        let mut synthetic: Vec<(String, Entry)> = Vec::new();
        let mut uncertain_after_corruption: Vec<String> = Vec::new();
        let source = self.read_source()?;
        let mut torn_tail = false;
        if let Some(source) = &source {
            state.byte_count = source.len();
            torn_tail = !source.is_empty() && source.last() != Some(&b'\n');
            for line in source.split(|b| *b == b'\n') {
                if line.is_empty() {
                    continue;
                }
                state.row_count += 1;
                if state.row_count > MAX_ROWS {
                    self.quarantine_text("Lifecycle ledger exceeds the maximum row count.")?;
                    return Err("Lifecycle ledger exceeds the maximum row count.".into());
                }
                if line.len() > MAX_LINE_BYTES {
                    self.quarantine_text("Lifecycle ledger row exceeds the maximum byte length.")?;
                    return Err("Lifecycle ledger row exceeds the maximum byte length.".into());
                }
                let value = match parse_line(line) {
                    Ok(v) => v,
                    Err(_) => {
                        self.mark_corruption(&mut state, &mut uncertain_after_corruption, line)?;
                        continue;
                    }
                };
                supported_version(&self.file, &value)?;
                if !is_entry(&value) {
                    self.mark_corruption(&mut state, &mut uncertain_after_corruption, line)?;
                    continue;
                }
                let Value::Object(entry) = value else { continue };
                let identity = text(&entry, "identity").unwrap_or_default().to_string();
                let prior = state.by_identity.get(&identity).and_then(Value::as_object).cloned();
                let invalid_history = invalid.contains(&identity)
                    || uncertain_after_corruption.contains(&identity)
                    || !has_valid_terminal_digests(&entry)
                    || !valid_continuation(prior.as_ref(), &entry);
                if invalid_history {
                    self.quarantine(line, Some(&mut state))?;
                    invalid.insert(identity.clone());
                    if !synthetic.iter().any(|(id, _)| *id == identity) {
                        let mut uncertain = uncertain_from(prior.as_ref().unwrap_or(&entry), prior.is_some());
                        let nested = pending_cleanup_session_id(entry.get("unresolvedCleanupResponse")).or_else(|| pending_cleanup_session_id(entry.get("response"))).or_else(|| text(&entry, "intendedSessionId").map(str::to_string));
                        if let Some(nested) = nested.as_deref().filter(|n| canonical_cleanup_session_id(Some(n))) {
                            uncertain.insert("uncertainCleanupSessionId".into(), nested.into());
                        }
                        let mut ids: Vec<String> = Vec::new();
                        for candidate in [text(&entry, "intendedSessionId").map(str::to_string), pending_cleanup_session_id(entry.get("response")), pending_cleanup_session_id(entry.get("unresolvedCleanupResponse")), nested] {
                            if let Some(id) = candidate.filter(|c| canonical_cleanup_session_id(Some(c))) && !ids.contains(&id) {
                                ids.push(id);
                            }
                        }
                        uncertain.insert("uncertainCleanupSessionIds".into(), Value::Array(ids.into_iter().map(Value::String).collect()));
                        synthetic.push((identity, uncertain));
                    }
                    continue;
                }
                state.by_identity.insert(identity, Value::Object(entry.clone()));
                state.entries.push(entry);
            }
        }
        *self.lock() = state;
        if torn_tail {
            let mut handle = open_append(&self.file)?;
            handle.write_all(b"\n").map_err(io)?;
            handle.sync_all().map_err(io)?;
            self.lock().byte_count += 1;
        }
        for (identity, uncertain) in synthetic {
            let has_accepted = self.lock().entries.iter().any(|e| text(e, "identity") == Some(identity.as_str()) && state_of(e) == "accepted");
            self.lock().by_identity.insert(identity, Value::Object(uncertain.clone()));
            if has_accepted {
                self.append(uncertain)?;
            }
        }
        for identity in uncertain_after_corruption {
            let entry = self.lock().by_identity.get(&identity).and_then(Value::as_object).cloned();
            if let Some(entry) = entry.filter(|e| !is_final(state_of(e))) {
                self.append(uncertain_from(&entry, true))?;
            }
        }
        // 효과가 끝난 뒤에 끝 표지가 적혔을 수 있으니, 다시 뜬 뒤에는 효과를 되풀이하지 않는다.
        let in_flight: Vec<Entry> = self.lock().by_identity.values().filter_map(Value::as_object).filter(|e| (state_of(e) == "effect_started" && !cleanup_pending(e)) || state_of(e) == "awaiting_ready").cloned().collect();
        for entry in in_flight {
            self.append(uncertain_from(&entry, true))?;
        }
        Ok(())
    }

    fn mark_corruption(&self, state: &mut Inner, uncertain: &mut Vec<String>, line: &[u8]) -> Result<(), String> {
        for (identity, latest) in &state.by_identity {
            if latest.as_object().is_some_and(|l| !is_final(state_of(l))) && !uncertain.contains(identity) {
                uncertain.push(identity.clone());
            }
        }
        self.quarantine(line, Some(state))
    }

    /// 원본 `#append`: 행 하나를 덧붙이고 동기화한다. 한도를 넘기면 압축한다.
    fn append(&self, entry: Entry) -> Result<Entry, String> {
        let mut line = serde_json::to_string(&Value::Object(entry.clone())).map_err(|e| e.to_string())?;
        line.push('\n');
        if line.len() - 1 > MAX_LINE_BYTES {
            return Err("Lifecycle ledger row exceeds the maximum byte length.".into());
        }
        if line.len() > MAX_BYTES {
            return Err("Lifecycle ledger append exceeds configured bounds.".into());
        }
        let identity = text(&entry, "identity").unwrap_or_default().to_string();
        let (rows, bytes, known) = {
            let state = self.lock();
            (state.row_count, state.byte_count, state.by_identity.contains_key(&identity))
        };
        if rows + 1 > MAX_ROWS || bytes + line.len() > MAX_BYTES {
            let replaced = if known { self.compact(Some(&entry), None)? } else { self.compact(None, Some((line.len(), 1)))? };
            if replaced {
                return Ok(entry);
            }
        }
        {
            let state = self.lock();
            if state.row_count + 1 > MAX_ROWS || state.byte_count + line.len() > MAX_BYTES {
                return Err("Lifecycle ledger append exceeds configured bounds.".into());
            }
        }
        let mut handle = open_append(&self.file)?;
        handle.write_all(line.as_bytes()).map_err(io)?;
        handle.sync_all().map_err(io)?;
        let mut state = self.lock();
        state.entries.push(entry.clone());
        state.by_identity.insert(identity, Value::Object(entry.clone()));
        state.row_count += 1;
        state.byte_count += line.len();
        Ok(entry)
    }

    /// 원본 `#compact`: 신원마다 첫 `accepted` 앵커와 마지막 행만 남기고, 한도를 넘으면 오래된 끝난 신원부터 축출한다. 바꿔 쓸 행이 있었으면 참.
    fn compact(&self, replacement: Option<&Entry>, incoming: Option<(usize, usize)>) -> Result<bool, String> {
        let (entries, mut compacted) = {
            let state = self.lock();
            (state.entries.clone(), state.by_identity.clone())
        };
        let mut anchors: Vec<(String, Entry)> = Vec::new();
        let mut witnesses: Vec<(String, Entry)> = Vec::new();
        for entry in &entries {
            let id = text(entry, "identity").unwrap_or_default();
            let latest = match replacement {
                Some(r) if text(r, "identity") == Some(id) => Some(r),
                _ => compacted.get(id).and_then(Value::as_object),
            };
            if state_of(entry) == "accepted" && !anchors.iter().any(|(a, _)| a == id) && entry.get("requestHash") == latest.and_then(|l| l.get("requestHash")) {
                anchors.push((id.to_string(), entry.clone()));
            }
            // unkeyed 레거시 행의 효과 시작 증거는 압축 시에도 보존해 pre-effect 거절로 오인되지 않게 한다(#7756).
            if entry.get("operationKey").is_none()
                && EFFECT_WITNESS_STATES.contains(&state_of(entry))
                && !witnesses.iter().any(|(w, _)| w == id)
                && entry.get("requestHash") == latest.and_then(|l| l.get("requestHash"))
            {
                witnesses.push((id.to_string(), entry.clone()));
            }
        }
        if let Some(r) = replacement {
            compacted.insert(text(r, "identity").unwrap_or_default().to_string(), Value::Object(r.clone()));
        }
        let build = |compacted: &Map<String, Value>| -> Result<Vec<Entry>, String> {
            let mut next = Vec::new();
            for (identity, latest) in compacted {
                let latest = latest.as_object().ok_or("Lifecycle ledger compaction requires an accepted identity anchor.")?;
                let anchor = anchors.iter().find(|(a, _)| a == identity).map(|(_, e)| e).ok_or("Lifecycle ledger compaction requires an accepted identity anchor.")?;
                let is_replaced_accepted = replacement.is_some_and(|r| text(r, "identity") == Some(identity.as_str())) && state_of(latest) == "accepted";
                next.push(if is_replaced_accepted { latest.clone() } else { anchor.clone() });
                if !is_replaced_accepted && state_of(latest) != "accepted" {
                    if latest.get("operationKey").is_none()
                        && !EFFECT_WITNESS_STATES.contains(&state_of(latest))
                        && let Some((_, witness)) = witnesses.iter().find(|(w, _)| w == identity)
                    {
                        next.push(witness.clone());
                    }
                    next.push(latest.clone());
                }
            }
            Ok(next)
        };
        let render = |rows: &[Entry]| -> Vec<u8> { rows.iter().map(|e| format!("{}\n", serde_json::to_string(&Value::Object(e.clone())).unwrap_or_default())).collect::<String>().into_bytes() };
        let mut snapshot = build(&compacted)?;
        let mut contents = render(&snapshot);
        let needs_eviction = match (incoming, replacement) {
            (Some((bytes, rows)), _) => snapshot.len() + rows > MAX_ROWS || contents.len() + bytes > MAX_BYTES,
            (None, None) => snapshot.len() >= MAX_ROWS || contents.len() >= MAX_BYTES,
            (None, Some(_)) => snapshot.len() > MAX_ROWS || contents.len() > MAX_BYTES,
        };
        if needs_eviction {
            let mut protected: Vec<String> = Vec::new();
            for latest in compacted.values().filter_map(Value::as_object) {
                for key in ["response", "unresolvedCleanupResponse"] {
                    if let Some(id) = latest.get(key).and_then(|r| r.pointer("/error/cleanup/uncertainRetirement/identity/createIdentity")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        protected.push(id.to_string());
                    }
                }
            }
            let mut evictable: Vec<Entry> = compacted
                .values()
                .filter_map(Value::as_object)
                .filter(|l| {
                    Some(text(l, "identity").unwrap_or_default()) != replacement.and_then(|r| text(r, "identity"))
                        && is_terminal(state_of(l))
                        && text(l, "operationKey").is_some()
                        && l.get("fingerprint").is_some()
                        && (!text(l, "operationKey").is_some_and(|k| k.starts_with("session.close\0")) || l.get("closeAuthorityBound") == Some(&Value::Bool(true)))
                        && !protected.iter().any(|p| Some(p.as_str()) == text(l, "identity"))
                        && !has_unsettled_cleanup(l.get("response"))
                        && !has_unsettled_cleanup(l.get("unresolvedCleanupResponse"))
                })
                .cloned()
                .collect();
            evictable.sort_by_key(|l| l.get("ts").and_then(Value::as_i64).unwrap_or(0));
            let weight = |identity: &str| -> (usize, usize) {
                let own: Vec<&Entry> = snapshot.iter().filter(|e| text(e, "identity") == Some(identity)).collect();
                (own.len(), own.iter().map(|e| serde_json::to_string(&Value::Object((*e).clone())).unwrap_or_default().len() + 1).sum())
            };
            let (mut rows, mut bytes) = (snapshot.len(), contents.len());
            let (extra_bytes, extra_rows) = incoming.unwrap_or((0, 0));
            let mut evicted: Vec<String> = Vec::new();
            for latest in &evictable {
                if rows <= MAX_ROWS / 2 && bytes <= MAX_BYTES / 2 && rows + extra_rows <= MAX_ROWS && bytes + extra_bytes <= MAX_BYTES {
                    break;
                }
                let identity = text(latest, "identity").unwrap_or_default();
                let (r, b) = weight(identity);
                rows -= r;
                bytes -= b;
                evicted.push(identity.to_string());
            }
            for identity in &evicted {
                compacted.shift_remove(identity);
            }
            snapshot = build(&compacted)?;
            contents = render(&snapshot);
        }
        if let Some((bytes, rows)) = incoming
            && (snapshot.len() + rows > MAX_ROWS || contents.len() + bytes > MAX_BYTES)
        {
            return Err("Lifecycle ledger append exceeds configured bounds.".into());
        }
        if snapshot.len() > MAX_ROWS || contents.len() > MAX_BYTES || snapshot.iter().any(|e| serde_json::to_string(&Value::Object(e.clone())).map(|s| s.len() > MAX_LINE_BYTES).unwrap_or(true)) {
            return Err("Lifecycle ledger compaction exceeds configured bounds.".into());
        }
        let dir = self.file.parent().ok_or("ledger path has no parent")?;
        let temporary = dir.join(format!(".lifecycle-ledger.{}.{}.{}.tmp", std::process::id(), now_ms(), crate::rand_hex(4)));
        let written = (|| -> std::io::Result<()> {
            let mut handle = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&temporary)?;
            handle.write_all(&contents)?;
            handle.sync_all()?;
            fs::rename(&temporary, &self.file)?;
            fs::File::open(dir)?.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&temporary);
            return Err(io(e));
        }
        let mut state = self.lock();
        state.entries = snapshot.clone();
        state.by_identity = compacted;
        state.row_count = snapshot.len();
        state.byte_count = contents.len();
        Ok(replacement.is_some())
    }

    pub fn warnings(&self) -> Vec<String> {
        self.lock().warnings.clone()
    }

    pub fn get(&self, identity: &str) -> Option<Entry> {
        self.lock().by_identity.get(identity).and_then(Value::as_object).cloned()
    }

    /// 원본 `begin`.
    pub fn begin(&self, identity: &str, request_hash: &str, meta: &Metadata) -> Result<Begin, String> {
        self.begin_checked(identity, request_hash, meta, |_| false)
    }

    /// 키 보유자 충돌 검사(`conflicts_with_key_holder`)를 원자적으로 함께 수행하는 `begin`.
    pub fn begin_checked(
        &self,
        identity: &str,
        request_hash: &str,
        meta: &Metadata,
        conflicts_with_key_holder: impl FnOnce(&Entry) -> bool,
    ) -> Result<Begin, String> {
        let (prior, key_conflict) = {
            let state = self.lock();
            let prior = state.by_identity.get(identity).and_then(Value::as_object).cloned();
            let key_conflict = if prior.is_none() {
                meta.operation_key.as_deref().is_some_and(|op_key| {
                    state
                        .by_identity
                        .values()
                        .filter_map(Value::as_object)
                        .rfind(|e| text(e, "operationKey") == Some(op_key))
                        .is_some_and(conflicts_with_key_holder)
                })
            } else {
                false
            };
            (prior, key_conflict)
        };
        if key_conflict {
            return Ok(Begin::IdempotencyConflict);
        }
        let Some(prior) = prior else {
            let mut row = Entry::new();
            row.insert("version".into(), STATE_VERSION.into());
            row.insert("identity".into(), identity.into());
            row.insert("requestHash".into(), request_hash.into());
            if let Some(v) = &meta.operation_key {
                row.insert("operationKey".into(), v.clone().into());
            }
            if let Some(v) = &meta.fingerprint {
                row.insert("fingerprint".into(), v.clone().into());
            }
            if let Some(v) = &meta.intended_session_id {
                row.insert("intendedSessionId".into(), v.clone().into());
            }
            if meta.close_authority_bound {
                row.insert("closeAuthorityBound".into(), true.into());
            }
            if meta.spawn_anchor {
                row.insert("spawnAnchor".into(), true.into());
            }
            row.insert("state".into(), "accepted".into());
            row.insert("ts".into(), now_ms().into());
            return Ok(Begin::New(self.append(row)?));
        };
        let prior_key = text(&prior, "operationKey");
        if text(&prior, "requestHash") != Some(request_hash) || (prior_key.is_some() && meta.operation_key.is_some() && prior_key != meta.operation_key.as_deref()) {
            return Ok(Begin::IdempotencyConflict);
        }
        let state = state_of(&prior).to_string();
        if is_terminal(&state) || (state == "effect_started" && cleanup_pending(&prior)) {
            return Ok(Begin::Replay(prior));
        }
        if state == "terminal_uncertain" {
            return Ok(Begin::TerminalUncertain(prior));
        }
        if state == "accepted" {
            return Ok(Begin::New(prior));
        }
        Ok(Begin::InProgress(prior))
    }

    /// 원본 `retryRefusal`: 재시도 가능한 `session.close`(`busy`) 또는 효과 전 `session.delete`(`live_session`/`unavailable`)를
    /// `accepted` 상태로 되돌려 같은 멱등성 열쇠로 다시 시도할 수 있게 한다.
    pub fn retry_refusal(&self, identity: &str) -> Result<(), String> {
        let previous = self.get(identity).ok_or("Cannot retry a settled lifecycle operation or one with effects")?;
        let op_key = text(&previous, "operationKey").unwrap_or_default();
        let state = state_of(&previous);
        let retryable = if op_key.starts_with("session.close\0") {
            matches!(state, "accepted" | "effect_started")
        } else if op_key.starts_with("session.delete\0") {
            state == "accepted"
        } else {
            false
        };
        if !retryable {
            return Err("Cannot retry a settled lifecycle operation or one with effects".into());
        }
        let mut reset = Entry::new();
        reset.insert("version".into(), previous.get("version").cloned().unwrap_or_else(|| STATE_VERSION.into()));
        reset.insert("identity".into(), identity.into());
        reset.insert("requestHash".into(), previous.get("requestHash").cloned().unwrap_or(Value::Null));
        for key in ["operationKey", "fingerprint", "intendedSessionId", "closeAuthorityBound"] {
            if let Some(val) = previous.get(key) {
                reset.insert(key.into(), val.clone());
            }
        }
        reset.insert("state".into(), "accepted".into());
        reset.insert("ts".into(), now_ms().into());
        self.compact(Some(&reset), None)?;
        Ok(())
    }

    /// 원본 `transition`: 끝난 신원에는 후속 행을 덧붙이지 않는다(되돌려 준다). `fields`의 값이 `Null`이면 키를 지운다(JS의 `undefined`).
    pub fn transition(&self, identity: &str, state: &str, fields: Entry) -> Result<Entry, String> {
        let previous = self.get(identity).ok_or("Unknown lifecycle identity")?;
        if is_terminal(state_of(&previous)) {
            return Ok(previous);
        }
        let mut next = previous.clone();
        for (key, value) in &fields {
            if value.is_null() {
                next.shift_remove(key);
            } else {
                next.insert(key.clone(), value.clone());
            }
        }
        next.insert("state".into(), state.into());
        next.insert("ts".into(), now_ms().into());
        let digest = |intended: Option<&Value>, response: &Value| {
            let mut wrapper = Map::new();
            wrapper.insert("intendedSessionId".into(), intended.cloned().unwrap_or(Value::Null));
            wrapper.insert("response".into(), response.clone());
            sha256_hex(&canonical_json(&Value::Object(wrapper)))
        };
        if cleanup_pending(&next) || state == "terminal_ok" {
            next.shift_remove("unresolvedCleanupResponse");
            next.shift_remove("unresolvedCleanupResponseDigest");
        } else if cleanup_pending(&previous) {
            let response = previous.get("response").cloned().unwrap_or(Value::Null);
            next.insert("unresolvedCleanupResponseDigest".into(), digest(previous.get("intendedSessionId"), &response).into());
            next.insert("unresolvedCleanupResponse".into(), response);
        }
        if cleanup_pending(&next) {
            let cleanup_id = next.get("response").and_then(|r| r.pointer("/error/cleanup/sessionId")).and_then(Value::as_str).map(str::to_string);
            if !canonical_cleanup_session_id(cleanup_id.as_deref()) {
                return Err("Cleanup response lacks a canonical session fence".into());
            }
            match text(&next, "intendedSessionId") {
                None => {
                    next.insert("intendedSessionId".into(), cleanup_id.clone().into());
                }
                Some(intended) if Some(intended) != cleanup_id.as_deref() => return Err("Cleanup response session does not match its outer lifecycle fence".into()),
                Some(_) => {}
            }
            let response = next.get("response").cloned().unwrap_or(Value::Null);
            next.insert("responseDigest".into(), digest(next.get("intendedSessionId"), &response).into());
        } else if fields.get("response").is_some_and(|r| !r.is_null()) && !fields.contains_key("responseDigest") || (is_final(state) && next.get("response").is_some() && next.get("responseDigest").is_none()) {
            let response = next.get("response").cloned().unwrap_or(Value::Null);
            next.insert("responseDigest".into(), sha256_hex(&canonical_json(&response)).into());
        }
        if let Some(Value::Object(effects)) = next.get("durableEffects").cloned()
            && !effects.contains_key("digest")
        {
            let mut stamped = effects.clone();
            stamped.insert("digest".into(), sha256_hex(&canonical_json(&Value::Object(effects))).into());
            next.insert("durableEffects".into(), Value::Object(stamped));
        }
        self.append(next)
    }

    pub fn find_by_operation_key(&self, operation_key: &str, fingerprint: Option<&str>) -> Option<Entry> {
        self.lock().by_identity.values().filter_map(Value::as_object).rfind(|e| text(e, "operationKey") == Some(operation_key) && fingerprint.is_none_or(|f| text(e, "fingerprint") == Some(f))).cloned()
    }

    pub fn find_any_by_operation_key(&self, operation_key: &str) -> Option<Entry> {
        self.find_by_operation_key(operation_key, None)
    }

    /// 원본 `hasLegacyIdentity`(#7756): 연산·열쇠 색인이 없는 행(v3 이전) 중 효과 전 거절로 증명되지 않은 행이 하나라도 있는가.
    pub fn has_legacy_identity(&self, ignore_final_rows: bool) -> bool {
        let state = self.lock();
        state.by_identity.values().filter_map(Value::as_object).any(|e| {
            e.get("operationKey").is_none()
                && e.get("spawnAnchor").is_none()
                && !(ignore_final_rows && is_final(state_of(e)))
                && !is_proven_pre_effect_refusal(&state.entries, e)
        })
    }

    /// 해당 세션을 가리키는 `terminal_uncertain` 행이 있는가(원본 `hasUncertainCleanupForSession`).
    pub fn has_uncertain_cleanup_for_session(&self, session_id: &str, excluding_identity: &str) -> bool {
        self.lock().by_identity.values().filter_map(Value::as_object).any(|e| {
            text(e, "identity") != Some(excluding_identity)
                && state_of(e) == "terminal_uncertain"
                && (text(e, "uncertainCleanupSessionId") == Some(session_id) || e.get("uncertainCleanupSessionIds").and_then(Value::as_array).is_some_and(|ids| ids.iter().any(|i| i.as_str() == Some(session_id))))
        })
    }

    /// 원본 `readTerminal`: 원장을 바꾸지 않고 파일에서 이 요청의 끝난 기록을 다시 읽는다.
    pub fn read_terminal(&self, identity: &str, request_hash: &str) -> ReadBack {
        let source = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.file) {
            Ok(mut handle) => {
                let Ok(meta) = handle.metadata() else { return ReadBack::Rejected("read-error") };
                if !meta.is_file() {
                    return ReadBack::Rejected("not-regular-file");
                }
                if meta.len() as usize > MAX_BYTES {
                    return ReadBack::Rejected("oversized-by-stat");
                }
                let mut bytes = Vec::new();
                if handle.read_to_end(&mut bytes).is_err() {
                    return ReadBack::Rejected("read-error");
                }
                bytes
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ReadBack::Absent,
            Err(_) => return ReadBack::Rejected("read-error"),
        };
        let final_newline = source.last() == Some(&b'\n');
        let complete = if final_newline { source.len() } else { source.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1) };
        let mut prior: Option<Entry> = None;
        let mut rows = 0usize;
        for line in source[..complete].split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            rows += 1;
            if rows > MAX_ROWS || line.len() > MAX_LINE_BYTES {
                return ReadBack::Rejected("bounds");
            }
            let Ok(value) = parse_line(line) else { return ReadBack::Rejected("undecodable") };
            if supported_version(&self.file, &value).is_err() {
                return ReadBack::Rejected("undecodable");
            }
            if value.get("identity").and_then(Value::as_str).is_some_and(|row| row != identity) {
                continue;
            }
            if !is_entry(&value) {
                return ReadBack::Rejected("shape");
            }
            let Value::Object(entry) = value else { return ReadBack::Rejected("shape") };
            if text(&entry, "identity") != Some(identity) {
                continue;
            }
            if text(&entry, "requestHash") != Some(request_hash) || !has_valid_terminal_digests(&entry) || !valid_continuation(prior.as_ref(), &entry) {
                return ReadBack::Rejected("row-not-attributable");
            }
            prior = Some(entry);
        }
        if !final_newline {
            let marker = format!("\"identity\":{}", Value::String(identity.to_string()));
            if String::from_utf8_lossy(&source[complete..]).contains(&marker) {
                return ReadBack::Rejected("partial-row");
            }
        }
        match prior {
            Some(latest) if is_final(state_of(&latest)) => ReadBack::Terminal(latest),
            _ => ReadBack::Absent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(key: &str) -> Metadata {
        Metadata { operation_key: Some(format!("session.create\0{key}")), fingerprint: Some("fp".into()), ..Metadata::default() }
    }

    fn terminal_fields(response: Value) -> Entry {
        let mut fields = Entry::new();
        fields.insert("response".into(), response);
        fields
    }

    #[test]
    fn 같은_신원은_끝난_결과를_재생하고_다른_입력은_충돌한다() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        assert!(matches!(ledger.begin("id1", "hash", &meta("k")).unwrap(), Begin::New(_)), "첫 요청은 새 행이어야 합니다");
        ledger.transition("id1", "terminal_ok", terminal_fields(json!({"ok": true, "result": {"sessionId": "s"}}))).unwrap();
        match ledger.begin("id1", "hash", &meta("k")).unwrap() {
            Begin::Replay(entry) => assert_eq!(entry["response"]["result"]["sessionId"], "s", "끝난 결과를 그대로 재생해야 합니다"),
            _ => panic!("같은 요청은 재생이어야 합니다"),
        }
        assert!(matches!(ledger.begin("id1", "other", &meta("k")).unwrap(), Begin::IdempotencyConflict), "다른 요청 해시는 충돌이어야 합니다");
    }

    #[test]
    fn 파일_형식은_원본_키_순서와_다이제스트를_따른다() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        ledger.begin("id1", "hash", &meta("k")).unwrap();
        let response = json!({"ok": true, "result": {"sessionId": "s"}});
        ledger.transition("id1", "terminal_ok", terminal_fields(response.clone())).unwrap();
        let text = fs::read_to_string(Ledger::path(dir.path())).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "accepted와 terminal_ok 두 행이어야 합니다");
        let accepted: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(accepted.as_object().unwrap().keys().collect::<Vec<_>>(), ["version", "identity", "requestHash", "operationKey", "fingerprint", "state", "ts"], "accepted 행의 키 순서가 원본과 다릅니다");
        let done: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(done["responseDigest"], sha256_hex(&canonical_json(&response)), "responseDigest는 canonicalJson의 sha256이어야 합니다");
    }

    #[test]
    fn 다시_열면_끝난_결과가_복구되고_진행_중_행은_불확실로_닫힌다() {
        let dir = tempfile::tempdir().unwrap();
        {
            let ledger = Ledger::open(dir.path()).unwrap();
            ledger.begin("done", "h1", &meta("a")).unwrap();
            ledger.transition("done", "terminal_ok", terminal_fields(json!({"ok": true, "result": {}}))).unwrap();
            ledger.begin("mid", "h2", &meta("b")).unwrap();
            ledger.transition("mid", "effect_started", Entry::new()).unwrap();
        }
        let reopened = Ledger::open(dir.path()).unwrap();
        assert_eq!(state_of(&reopened.get("done").unwrap()), "terminal_ok", "끝난 행은 그대로 복구돼야 합니다");
        assert_eq!(state_of(&reopened.get("mid").unwrap()), "terminal_uncertain", "효과가 시작된 행은 재시도하지 않고 불확실로 닫아야 합니다");
        assert!(matches!(reopened.begin("mid", "h2", &meta("b")).unwrap(), Begin::TerminalUncertain(_)), "불확실 행은 재시도 대신 불확실을 알려야 합니다");
    }

    #[test]
    fn 손상된_줄은_격리하고_끊긴_꼬리는_봉인한다() {
        let dir = tempfile::tempdir().unwrap();
        {
            let ledger = Ledger::open(dir.path()).unwrap();
            ledger.begin("id1", "h", &meta("k")).unwrap();
        }
        let file = Ledger::path(dir.path());
        let mut handle = OpenOptions::new().append(true).open(&file).unwrap();
        handle.write_all(b"not json\n{\"identity\":\"x\"").unwrap();
        drop(handle);
        let reopened = Ledger::open(dir.path()).unwrap();
        assert!(fs::read_to_string(format!("{}.corrupt", file.display())).unwrap().contains("not json"), "손상 줄은 .corrupt로 격리돼야 합니다");
        assert_eq!(state_of(&reopened.get("id1").unwrap()), "terminal_uncertain", "손상 뒤 끝나지 않은 신원은 불확실이어야 합니다");
        assert!(fs::read(&file).unwrap().ends_with(b"\n"), "끊긴 꼬리는 개행으로 봉인돼야 합니다");
    }

    #[test]
    fn 새_상태_버전은_열기를_거절한다() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("sdk")).unwrap();
        fs::write(Ledger::path(dir.path()), "{\"version\":2,\"identity\":\"a\"}\n").unwrap();
        assert!(Ledger::open(dir.path()).err().unwrap().contains("Unsupported SDK state version 2"), "지원하지 않는 버전은 fail-closed여야 합니다");
    }

    #[test]
    fn 읽기_되돌림은_끝난_행만_증거로_인정한다() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        ledger.begin("id1", "h", &meta("k")).unwrap();
        assert!(matches!(ledger.read_terminal("id1", "h"), ReadBack::Absent), "accepted만 있으면 없음이어야 합니다");
        ledger.transition("id1", "terminal_error", terminal_fields(json!({"ok": false, "error": {"code": "x", "message": "m"}}))).unwrap();
        assert!(matches!(ledger.read_terminal("id1", "h"), ReadBack::Terminal(_)), "끝난 행은 되읽혀야 합니다");
        assert!(matches!(ledger.read_terminal("id1", "other"), ReadBack::Rejected("row-not-attributable")), "다른 요청 해시는 거부돼야 합니다");
    }

    #[test]
    fn 끝난_행에는_후속_행을_붙이지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        ledger.begin("id1", "h", &meta("k")).unwrap();
        ledger.transition("id1", "terminal_ok", terminal_fields(json!({"ok": true}))).unwrap();
        let again = ledger.transition("id1", "terminal_error", terminal_fields(json!({"ok": false}))).unwrap();
        assert_eq!(state_of(&again), "terminal_ok", "끝난 행은 바뀌면 안 됩니다");
        assert_eq!(fs::read_to_string(Ledger::path(dir.path())).unwrap().lines().count(), 2, "후속 행이 파일에 붙으면 안 됩니다");
    }

    #[test]
    fn canonical_json은_키를_정렬하고_정수를_정수로_찍는다() {
        assert_eq!(canonical_json(&json!({"b": 1, "a": [1.0, "x"], "c": null})), "{\"a\":[1,\"x\"],\"b\":1,\"c\":null}", "canonicalJson 모양이 원본과 다릅니다");
    }

    #[test]
    fn completed_cleanup_is_settled_and_pre_effect_refusal_does_not_fence_legacy() {
        // #8144: all lifecycleFiles completed without uncertainRetirement => settled (evictable)
        let settled = json!({
            "ok": false,
            "error": {
                "code": "cleanup_pending",
                "cleanup": {
                    "sessionId": "s1",
                    "lifecycleFiles": [{"path": "/a", "completed": true}]
                }
            }
        });
        assert!(!has_unsettled_cleanup(Some(&settled)));
        let unsettled = json!({
            "ok": false,
            "error": {
                "code": "cleanup_pending",
                "cleanup": {
                    "sessionId": "s1",
                    "lifecycleFiles": [{"path": "/a", "completed": false}]
                }
            }
        });
        assert!(has_unsettled_cleanup(Some(&unsettled)));
        let with_retirement = json!({
            "ok": false,
            "error": {
                "code": "cleanup_pending",
                "cleanup": {
                    "sessionId": "s1",
                    "lifecycleFiles": [{"path": "/a", "completed": true}],
                    "uncertainRetirement": {"identity": {"createIdentity": "c1"}}
                }
            }
        });
        assert!(has_unsettled_cleanup(Some(&with_retirement)));

        // #7756: unkeyed pre-effect refusal (unknown_model_profile) without witness is ignored by has_legacy_identity
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        ledger.begin("legacy-pre", "h1", &Metadata::default()).unwrap();
        ledger
            .transition(
                "legacy-pre",
                "terminal_error",
                terminal_fields(json!({"ok": false, "error": {"code": "unknown_model_profile", "message": "bad profile"}})),
            )
            .unwrap();
        assert!(!ledger.has_legacy_identity(false));

        // Same code AFTER effect_started witness MUST still fence
        ledger.begin("legacy-post", "h2", &Metadata::default()).unwrap();
        ledger.transition("legacy-post", "effect_started", Entry::new()).unwrap();
        ledger
            .transition(
                "legacy-post",
                "terminal_error",
                terminal_fields(json!({"ok": false, "error": {"code": "unknown_model_profile", "message": "after effect"}})),
            )
            .unwrap();
        assert!(ledger.has_legacy_identity(false));
    }

    #[test]
    fn retry_refusal_resets_close_and_delete_to_accepted_and_bounded_reader_enforces_cap() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path()).unwrap();
        let close_meta = Metadata {
            operation_key: Some("session.close\0k-close".into()),
            fingerprint: Some("fp-c".into()),
            intended_session_id: Some("s1".into()),
            ..Metadata::default()
        };
        ledger.begin("close-1", "hc", &close_meta).unwrap();
        ledger.transition("close-1", "effect_started", Entry::new()).unwrap();
        ledger.retry_refusal("close-1").unwrap();
        assert_eq!(state_of(&ledger.get("close-1").unwrap()), "accepted");
        assert!(matches!(ledger.begin("close-1", "hc", &close_meta).unwrap(), Begin::New(_)));

        let del_meta = Metadata {
            operation_key: Some("session.delete\0k-del".into()),
            fingerprint: Some("fp-d".into()),
            intended_session_id: Some("s1".into()),
            ..Metadata::default()
        };
        ledger.begin("del-1", "hd", &del_meta).unwrap();
        ledger.retry_refusal("del-1").unwrap();
        ledger.transition("del-1", "effect_started", Entry::new()).unwrap();
        assert!(ledger.retry_refusal("del-1").is_err(), "session.delete with effects started cannot retry_refusal");

        // #7955 bounded regular-file reader
        let small = dir.path().join("small.json");
        fs::write(&small, b"12345").unwrap();
        assert_eq!(read_bounded_regular_file(&small, 5).unwrap(), b"12345");
        assert!(read_bounded_regular_file(&small, 4).is_err());
    }
}

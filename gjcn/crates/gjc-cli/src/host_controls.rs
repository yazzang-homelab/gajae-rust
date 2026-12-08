//! 세션 호스트의 v0.22.5 확장 제어·조회 모음(`host.rs`의 자식 모듈).
//!
//! 원본 `packages/coding-agent/src/sdk/`의 다음 계약을 1:1 구현한다:
//! - `preflight-admissions.ts`: `PreflightAdmissionLedger` (`turn.result` 프리플라이트 관측 `#7867`/`#7872`)
//! - `host/websocket-transport.ts`: `sdkEndpointAttachedClients` (`session_host_observer_v1` 제외 `#8161`)
//! - `diff-observation.ts`: `diff.scopes`(Q47), `diff.summary`(Q48), `diff.file`(Q49) (`#7736`)
//! - `composer-observation.ts`: `composer.catalog`(Q43), `composer.complete`(Q44), `session.info`(Q45)
//! - `side-conversation.ts`: `btw.open|submit|cancel|close`, `btw.read`(Q46)
//! - `operator-controls.ts`: `operator.execute|cancel`, `operator.read`(Q39) (`#7737`)
//! - `activity-controls.ts`: `activity.snapshot`(Q40), `activity.detail`(Q41), `mcp.snapshot`(Q42), `activity.*`, `mcp.*` (`#7975`/`#7979`)
//! - `preference-controls.ts`: `model.roles.get`(Q35), `model.role.set`, `model.select`, `model.profile.select`, `config.write`
//! - `authorization-controls.ts` / `provider-setup-controls.ts`: 보안 로컬 `auth.*`(Q36–Q38, Q50, C65–C68, C85–C87) · `provider.*`(Q55–Q56, C90–C92) (`#7733`, `#8188`–`#8191`, `#8267`, `#8285`)
//! - `revision-controls.ts`: `session.revise`(C84) 및 `capture_session_view` / `restore_session_view` (`#7793`)

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gjc_ai::loopback_transport::{is_direct_loopback_host, is_loopback_host};
use gjc_ai::provider_auth_catalog::{
    extract_structured_api_key_token, get_provider_auth_descriptor, is_header_compatible_api_key,
    list_env_api_key_names, list_provider_auth_descriptors,
};
use gjc_ai::provider_presets::{find_provider_preset, provider_presets};
use gjc_core::Cancel;
use gjc_sdk::protocol::{contains_secret_config_key, is_secret_config_key};
use gjc_sdk::revision::{NormalizedRevisionInput, normalize_sdk_revision_input, valid_revision_entry_id};
use gjc_session::auth_store::AuthDb;
use gjc_session::Paths;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::*;

pub(super) const RESPONSE_CEILING_BYTES: usize = 1024 * 1024;
pub(super) const SESSION_HOST_OBSERVER_CAPABILITY: &str = "session_host_observer_v1";

// ============================================================================
// 1. Attached-clients global registry (`sdkEndpointAttachedClients`, #8161)
// ============================================================================

fn serving_endpoints() -> &'static Mutex<HashMap<String, Arc<AtomicUsize>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<AtomicUsize>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 이 프로세스가 서빙 중인 `session_id`의 일반 SDK 클라이언트 수(옵저버 제외).
/// 서빙 중이 아니면 `None`.
#[allow(dead_code)] // Wave 3 `runtime.rs`/HUD hookup (#8161)
pub(crate) fn sdk_endpoint_attached_clients(session_id: &str) -> Option<usize> {
    let map = serving_endpoints()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(session_id).map(|c| c.load(Ordering::Acquire))
}

pub(super) fn register_serving_endpoint(session_id: &str, counter: Arc<AtomicUsize>) {
    let mut map = serving_endpoints()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(session_id.to_string(), counter);
}

pub(super) fn unregister_serving_endpoint(session_id: &str, counter: &Arc<AtomicUsize>) {
    let mut map = serving_endpoints()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.get(session_id).is_some_and(|existing| Arc::ptr_eq(existing, counter)) {
        map.remove(session_id);
    }
}

// ============================================================================
// 2. PreflightAdmissionLedger (`preflight-admissions.ts`, #7867 / #7872)
// ============================================================================

const REJECTED_ADMISSION_CAPACITY: usize = 256;
const REJECTED_ADMISSION_MESSAGE: &str = "The submission was rejected before it was accepted. It never ran and was not recorded in the transcript; submit it again.";

#[derive(Clone, Debug)]
struct Admission {
    kind: &'static str,
    client_ref: String,
    command_id: String,
    turn_id: String,
}

#[derive(Clone, Debug)]
struct RejectedAdmission {
    admission: Admission,
    rejected_at: u64,
    error_code: String,
    error_message: String,
}

/// 클라이언트 참조 제출의 프리플라이트 관측 장부.
#[derive(Default)]
pub(super) struct PreflightAdmissionLedger {
    pending: HashMap<String, Admission>,
    rejected: HashMap<String, RejectedAdmission>,
    rejected_order: VecDeque<String>,
}

impl PreflightAdmissionLedger {
    fn key(kind: &str, client_ref: &str) -> String {
        format!("{kind}\0{client_ref}")
    }

    pub(super) fn admitted(&mut self, kind: &'static str, client_ref: Option<&str>, command_id: &str, turn_id: &str) {
        let Some(client_ref) = client_ref else { return };
        let key = Self::key(kind, client_ref);
        self.rejected.remove(&key);
        self.rejected_order.retain(|k| k != &key);
        self.pending.insert(
            key,
            Admission {
                kind,
                client_ref: client_ref.to_string(),
                command_id: command_id.to_string(),
                turn_id: turn_id.to_string(),
            },
        );
    }

    pub(super) fn accepted(&mut self, kind: &str, client_ref: Option<&str>) {
        let Some(client_ref) = client_ref else { return };
        self.pending.remove(&Self::key(kind, client_ref));
    }

    pub(super) fn rejected(&mut self, kind: &str, client_ref: Option<&str>, code: &str, now: u64) {
        let Some(client_ref) = client_ref else { return };
        let key = Self::key(kind, client_ref);
        let Some(admission) = self.pending.remove(&key) else { return };
        if code == "model_not_selected" {
            return;
        }
        let safe = if safe_code(code) { code.to_string() } else { "prompt_failed".to_string() };
        self.rejected.insert(
            key.clone(),
            RejectedAdmission {
                admission,
                rejected_at: now,
                error_code: safe,
                error_message: REJECTED_ADMISSION_MESSAGE.to_string(),
            },
        );
        self.rejected_order.retain(|k| k != &key);
        self.rejected_order.push_back(key);
        while self.rejected.len() > REJECTED_ADMISSION_CAPACITY {
            if let Some(oldest) = self.rejected_order.pop_front() {
                self.rejected.remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub(super) fn lookup(
        &self,
        kind: &str,
        client_ref: Option<&str>,
        pair: Option<(&str, &str)>,
    ) -> Option<Value> {
        let find_pending = || -> Option<&Admission> {
            if let Some(cref) = client_ref {
                return self.pending.get(&Self::key(kind, cref));
            }
            let (cmd, turn) = pair?;
            self.pending
                .values()
                .find(|a| a.kind == kind && a.command_id == cmd && a.turn_id == turn)
        };
        if let Some(pending) = find_pending() {
            return Some(json!({
                "status": "admitted",
                "kind": pending.kind,
                "clientRef": pending.client_ref,
                "commandId": pending.command_id,
                "turnId": pending.turn_id,
                "receiptState": "absent",
            }));
        }
        let find_rejected = || -> Option<&RejectedAdmission> {
            if let Some(cref) = client_ref {
                return self.rejected.get(&Self::key(kind, cref));
            }
            let (cmd, turn) = pair?;
            self.rejected
                .values()
                .find(|r| r.admission.kind == kind && r.admission.command_id == cmd && r.admission.turn_id == turn)
        };
        let rejected = find_rejected()?;
        Some(json!({
            "status": "failed",
            "kind": rejected.admission.kind,
            "clientRef": rejected.admission.client_ref,
            "commandId": rejected.admission.command_id,
            "turnId": rejected.admission.turn_id,
            "terminalAt": rejected.rejected_at,
            "receiptState": "missing",
            "error": {
                "code": rejected.error_code,
                "message": rejected.error_message,
            },
        }))
    }
}

// ============================================================================
// 3. Redaction & Sensitivity helpers
// ============================================================================

fn secret_value_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:-----BEGIN (?:[A-Z ]*PRIVATE KEY|OPENSSH)|\bBearer\s+\S+|\b(?:sk|ghp|github_pat)[-_][A-Za-z0-9_-]{16,}|https?://[^\s/]+:[^\s/]+@)").ok()
    })
    .as_ref()
}

fn sensitive_path_part_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:\.env(?:\..*)?|\.envrc|\.git|\.gjc|\.pi|\.ssh|\.aws|\.azure|\.gnupg|\.docker|\.netrc|_netrc|\.npmrc|\.pypirc|\.git-credentials|auth\.(?:db|json)(?:[-.].*)?|credentials(?:\..*)?|secrets\.json|application_default_credentials\.json|.*\.(?:pem|key|p12|pfx|kdbx|db|sqlite|sqlite3)(?:[-.].*)?)$").ok()
    })
    .as_ref()
}

fn is_sensitive_path(file: &str) -> bool {
    let Some(re) = sensitive_path_part_regex() else { return true };
    file.split(['/', '\\']).any(|part| re.is_match(part))
}

fn collect_stored_secrets(paths: Option<&Paths>) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    let Some(paths) = paths else { return secrets };
    let db = AuthDb::new(&paths.agent_db());
    let Ok(rows) = db.list_active_all() else { return secrets };
    for row in rows {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&row.data) {
            for field in ["key", "access", "refresh", "token"] {
                if let Some(val) = obj.get(field).and_then(Value::as_str)
                    && !val.trim().is_empty()
                    && !val.starts_with('!')
                {
                    secrets.push(val.to_string());
                    if let Some(tok) = extract_structured_api_key_token(val) {
                        secrets.push(tok);
                    }
                }
            }
        }
    }
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    secrets
}

fn redact_with_secrets(mut text: String, secrets: &[String], replacement: &str) -> String {
    for secret in secrets {
        if !secret.is_empty() && text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), replacement);
        }
    }
    if let Some(re) = secret_value_regex() {
        text = re.replace_all(&text, replacement).into_owned();
    }
    text
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

fn client_query_result(id: &str, result: Value) -> Value {
    let response = json!({"type": "query_response", "id": id, "ok": true, "result": result});
    if response.to_string().len() <= RESPONSE_CEILING_BYTES {
        response
    } else {
        query_err(id, "response_too_large", "The live observation exceeds the response byte ceiling.")
    }
}

fn exact_keys(input: &Map<String, Value>, required: &[&str], optional: &[&str]) -> bool {
    required.iter().all(|k| input.contains_key(*k))
        && input.keys().all(|k| required.contains(&k.as_str()) || optional.contains(&k.as_str()))
}

// ============================================================================
// 4. Diff Observation (`diff-observation.ts`, Q47/Q48/Q49, #7736)
// ============================================================================

const DIFF_MAX_FILES: usize = 100;
const DIFF_MAX_FILE_BYTES: usize = 32_000;
const DIFF_MAX_RESPONSE_BYTES: usize = 1_048_576;
const DIFF_MAX_COMMAND_BYTES: usize = 4_194_304;
const DIFF_MAX_READ_BYTES: usize = 16_777_216;

#[derive(Clone)]
struct FrozenDiffRow {
    id: String,
    path: String,
    body: String,
    status: String,
    truncated: bool,
    withheld: bool,
}

#[derive(Default)]
pub(super) struct DiffState {
    files: HashMap<String, FrozenDiffRow>,
}

struct StatusRow {
    path: String,
    previous: Option<String>,
    status: String,
    representable: bool,
}

fn parse_porcelain_z(bytes: &[u8]) -> Result<Vec<StatusRow>, (&'static str, &'static str)> {
    let mut records: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == 0 {
            if let Some(slice) = bytes.get(start..idx) {
                records.push(slice);
            }
            start = idx + 1;
        }
    }
    if start != bytes.len() {
        return Err(("git_failure", "The Git diff could not be read."));
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < records.len() {
        let Some(&rec) = records.get(i) else { break };
        i += 1;
        if rec.is_empty() {
            continue;
        }
        if rec.len() < 4 || rec.get(2) != Some(&b' ') {
            return Err(("git_failure", "The Git diff could not be read."));
        }
        let b0 = *rec.first().unwrap_or(&0);
        let b1 = *rec.get(1).unwrap_or(&0);
        if b0 > 127 || b1 > 127 {
            return Err(("git_failure", "The Git diff could not be read."));
        }
        let status = format!("{}{}", char::from(b0), char::from(b1));
        let path_bytes = rec.get(3..).unwrap_or(&[]);
        let (path, mut representable) = match std::str::from_utf8(path_bytes) {
            Ok(s) => (s.to_string(), true),
            Err(_) => (String::from_utf8_lossy(path_bytes).into_owned(), false),
        };
        let mut previous = None;
        if status.contains('R') || status.contains('C') {
            let Some(&prev_rec) = records.get(i) else {
                return Err(("git_failure", "The Git diff could not be read."));
            };
            i += 1;
            if prev_rec.is_empty() {
                return Err(("git_failure", "The Git diff could not be read."));
            }
            let (prev_path, prev_ok) = match std::str::from_utf8(prev_rec) {
                Ok(s) => (s.to_string(), true),
                Err(_) => (String::from_utf8_lossy(prev_rec).into_owned(), false),
            };
            previous = Some(prev_path);
            representable &= prev_ok;
        }
        out.push(StatusRow { path, previous, status, representable });
    }
    Ok(out)
}

fn path_inside_root(root: &Path, target: &Path) -> bool {
    target.starts_with(root)
}

fn safe_diff_path(root: &Path, rel: &str) -> bool {
    if is_sensitive_path(rel) || Path::new(rel).is_absolute() {
        return false;
    }
    let mut cur = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || *part == "." || *part == ".." {
            return false;
        }
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
                let is_last = idx + 1 == parts.len();
                if is_last && !meta.file_type().is_file() {
                    return false;
                }
                if !is_last && !meta.file_type().is_dir() {
                    return false;
                }
                let Ok(real) = fs::canonicalize(&cur) else { return false };
                if !path_inside_root(root, &real) {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
    }
    true
}

fn run_git_bounded(dir: &Path, args: &[&str], allowed_codes: &[i32], total_read: &mut usize) -> Result<(Vec<u8>, i32), (&'static str, &'static str)> {
    let out = Command::new("git")
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| ("git_failure", "The Git diff could not be read."))?;
    let code = out.status.code().unwrap_or(-1);
    *total_read = total_read.saturating_add(out.stdout.len());
    if out.stdout.len() > DIFF_MAX_COMMAND_BYTES || *total_read > DIFF_MAX_READ_BYTES {
        return Err(("diff_too_large", "The diff exceeds its read or time budget."));
    }
    if !allowed_codes.contains(&code) {
        return Err(("git_failure", "The Git diff could not be read."));
    }
    Ok((out.stdout, code))
}

fn has_symlink_mode_line(body: &str) -> bool {
    body.lines().any(|line| {
        matches!(
            line,
            "old mode 120000" | "new mode 120000" | "new file mode 120000" | "deleted file mode 120000"
        ) || (line.starts_with("index ") && line.ends_with(" 120000"))
    })
}

impl DiffState {
    fn summary(&mut self, cwd: &Path, secrets: &[String]) -> Result<Value, (&'static str, &'static str)> {
        let mut total_read = 0usize;
        let (probe, code) = run_git_bounded(cwd, &["rev-parse", "--is-inside-work-tree"], &[0, 128], &mut total_read)?;
        if code != 0 || String::from_utf8_lossy(&probe).trim() != "true" {
            return Err(("not_git_repository", "Diff queries require a Git working tree."));
        }
        let (top_raw, _) = run_git_bounded(cwd, &["rev-parse", "--show-toplevel"], &[0], &mut total_read)?;
        let top_str = String::from_utf8_lossy(&top_raw).trim_end_matches(['\r', '\n']).to_string();
        let root = fs::canonicalize(&top_str).map_err(|_| ("git_failure", "The Git diff could not be read."))?;
        let (status_raw, _) = run_git_bounded(
            &root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--ignore-submodules=dirty", "--"],
            &[0],
            &mut total_read,
        )?;
        let rows = parse_porcelain_z(&status_raw)?;
        self.files.clear();

        let mut truncated_any = false;
        let mut reasons: Vec<&'static str> = Vec::new();
        let mut add_reason = |r: &'static str| {
            truncated_any = true;
            if !reasons.contains(&r) {
                reasons.push(r);
            }
        };
        let mut bytes = 1024usize;
        let mut summaries = Vec::new();
        for row in rows.iter().take(DIFF_MAX_FILES) {
            let mut paths = vec![row.path.as_str()];
            if let Some(prev) = row.previous.as_deref() {
                paths.push(prev);
            }
            let mut withheld = !row.representable
                || paths.iter().any(|p| secrets.iter().any(|s| !s.is_empty() && p.contains(s.as_str())));
            if row.representable && paths.iter().any(|p| !safe_diff_path(&root, p)) {
                withheld = true;
            }
            let mut body = String::new();
            if !withheld {
                let flags = ["--no-ext-diff", "--no-textconv", "--no-color", "--ignore-submodules=dirty"];
                if row.status == "??" {
                    let mut args = vec!["diff"];
                    args.extend_from_slice(&flags);
                    args.extend_from_slice(&["--no-index", "--", "/dev/null", &row.path]);
                    let (raw, _) = run_git_bounded(&root, &args, &[0, 1], &mut total_read)?;
                    body.push_str(&String::from_utf8_lossy(&raw));
                } else {
                    let s0 = row.status.as_bytes().first().copied().unwrap_or(b' ');
                    let s1 = row.status.as_bytes().get(1).copied().unwrap_or(b' ');
                    if s0 != b' ' {
                        let mut args = vec!["diff", "--cached"];
                        args.extend_from_slice(&flags);
                        args.push("--");
                        args.extend(paths.iter().copied());
                        let (raw, _) = run_git_bounded(&root, &args, &[0], &mut total_read)?;
                        body.push_str(&String::from_utf8_lossy(&raw));
                    }
                    if s1 != b' ' {
                        let mut args = vec!["diff"];
                        args.extend_from_slice(&flags);
                        args.push("--");
                        args.extend(paths.iter().copied());
                        let (raw, _) = run_git_bounded(&root, &args, &[0], &mut total_read)?;
                        body.push_str(&String::from_utf8_lossy(&raw));
                    }
                }
                if has_symlink_mode_line(&body) || paths.iter().any(|p| !safe_diff_path(&root, p)) {
                    withheld = true;
                }
            }
            body = if withheld { String::new() } else { redact_with_secrets(body, secrets, "[REDACTED]") };
            let file_truncated = body.len() > DIFF_MAX_FILE_BYTES;
            if file_truncated {
                add_reason("file_bytes");
            }
            let bounded_body = truncate_utf8_bytes(&body, DIFF_MAX_FILE_BYTES).to_string();
            let display_path = redact_with_secrets(row.path.clone(), secrets, "[REDACTED]");
            let entry_ref = uuid::Uuid::new_v4().to_string();
            let item_json = json!({
                "id": display_path,
                "path": display_path,
                "body": bounded_body,
                "status": row.status,
                "truncated": file_truncated,
                "withheld": withheld,
            });
            let item_size = item_json.to_string().len() + 1;
            if bytes + item_size > DIFF_MAX_RESPONSE_BYTES {
                add_reason("total_bytes");
                break;
            }
            bytes += item_size;
            summaries.push(json!({
                "ref": entry_ref,
                "path": display_path,
                "status": row.status,
                "truncated": file_truncated,
                "withheld": withheld,
            }));
            self.files.insert(
                entry_ref,
                FrozenDiffRow {
                    id: display_path.clone(),
                    path: display_path,
                    body: bounded_body,
                    status: row.status.clone(),
                    truncated: file_truncated,
                    withheld,
                },
            );
        }
        let omitted_files = rows.len().saturating_sub(summaries.len());
        if rows.len() > DIFF_MAX_FILES {
            add_reason("file_count");
        }
        Ok(json!({
            "scope": "working-tree",
            "snapshotId": uuid::Uuid::new_v4().to_string(),
            "files": summaries,
            "truncated": truncated_any,
            "omittedFiles": omitted_files,
            "truncationReasons": reasons,
        }))
    }
}

// ============================================================================
// 5. Composer Observation & Session Info HUD (`composer-observation.ts`)
// ============================================================================

const COMPOSER_MAX_TEXT_CHARS: usize = 32_000;
const COMPOSER_MAX_COMMANDS: usize = 256;
const COMPOSER_MAX_COMPLETIONS: usize = 100;

const BUILTIN_SLASH_COMMANDS: &[(&str, &str)] = &[
    ("help", "Show available commands"),
    ("model", "Switch active model"),
    ("effort", "Set thinking effort level"),
    ("plan", "Toggle plan mode"),
    ("goal", "Manage session goal mode"),
    ("compact", "Compact conversation context"),
    ("clear", "Clear current session context"),
    ("btw", "Ask an ephemeral side question"),
    ("diff", "Inspect working tree diff"),
    ("rename", "Rename current session"),
    ("move", "Move session working directory"),
    ("export", "Export session to HTML"),
    ("reload", "Reload runtime configuration"),
    ("login", "Sign in to a provider"),
    ("logout", "Sign out from a provider"),
    ("usage", "Show session usage statistics"),
    ("mcp", "Inspect or control MCP servers"),
    ("jobs", "Inspect background jobs"),
    ("resume", "Resume another session"),
    ("fork", "Fork the current session"),
    ("new", "Start a new session"),
];

fn valid_utf16_cursor(text: &str, cursor: usize) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if cursor > utf16.len() {
        return false;
    }
    if cursor > 0 && cursor < utf16.len() {
        let prev = utf16.get(cursor - 1).copied().unwrap_or(0);
        let curr = utf16.get(cursor).copied().unwrap_or(0);
        if (0xD800..=0xDBFF).contains(&prev) && (0xDC00..=0xDFFF).contains(&curr) {
            return false;
        }
    }
    true
}

fn utf16_offset_to_byte(text: &str, utf16_cursor: usize) -> Option<usize> {
    if !valid_utf16_cursor(text, utf16_cursor) {
        return None;
    }
    let mut units = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if units == utf16_cursor {
            return Some(byte_idx);
        }
        units += ch.len_utf16();
    }
    (units == utf16_cursor).then_some(text.len())
}

fn display_safe_command_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn sanitize_single_line(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c })
        .collect();
    truncate_chars(cleaned.trim(), max_chars)
}

fn git_branch_label(cwd: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["--no-optional-locks", "rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    if raw == "HEAD" { Some("detached".to_string()) } else { Some(raw) }
}

// ============================================================================
// 6. Side Conversations (`side-conversation.ts`, C80-C83 / Q46)
// ============================================================================

const SIDE_MAX_DELTA_CHUNKS: usize = 256;
const SIDE_MAX_DELTA_CHARS: usize = 32 * 1024;
const SIDE_MAX_QUESTION_BYTES: usize = 16 * 1024;
const SIDE_MAX_ANSWER_BYTES: usize = 32 * 1024;
const SIDE_MAX_CONTEXT_TURNS: usize = 12;
const SIDE_MAX_CONTEXT_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct SideTurn {
    id: String,
    question: String,
    answer: String,
    status: &'static str,
    cleanup: &'static str,
}

#[derive(Clone)]
struct SideDelta {
    sequence: u64,
    turn_id: String,
    text: String,
}

struct SideConversation {
    id: String,
    generation: u64,
    revision: u64,
    turns: Vec<SideTurn>,
    exchanges: Vec<(String, String)>,
    secrets: Vec<String>,
    active_turn_id: Option<String>,
    active_cancel: Option<Cancel>,
    deltas: VecDeque<SideDelta>,
    delta_chars: usize,
    sequence: u64,
    dropped_through: u64,
}

#[derive(Default)]
pub(super) struct SideState {
    conversation: Option<SideConversation>,
    generation: u64,
}

impl SideConversation {
    fn cursor_str(&self, seq: u64) -> String {
        format!("{}:{seq}", self.id)
    }

    fn drop_oldest_delta(&mut self) {
        if let Some(delta) = self.deltas.pop_front() {
            self.delta_chars = self.delta_chars.saturating_sub(delta.text.chars().count());
            self.dropped_through = delta.sequence;
        }
    }

    fn bound(&mut self) {
        let mut bytes: usize = self.turns.iter().map(|t| t.question.len() + t.answer.len()).sum();
        while self.turns.len() > 1 && (self.turns.len() > SIDE_MAX_CONTEXT_TURNS || bytes > SIDE_MAX_CONTEXT_BYTES) {
            let removed = self.turns.remove(0);
            bytes = bytes.saturating_sub(removed.question.len() + removed.answer.len());
            while self.deltas.front().is_some_and(|d| d.turn_id == removed.id) {
                self.drop_oldest_delta();
            }
        }
        while self.deltas.len() > SIDE_MAX_DELTA_CHUNKS || self.delta_chars > SIDE_MAX_DELTA_CHARS {
            self.drop_oldest_delta();
        }
    }

    fn append_delta(&mut self, turn_id: &str, raw: &str) {
        let safe = redact_with_secrets(raw.to_string(), &self.secrets, "«redacted»");
        let Some(turn) = self.turns.iter_mut().find(|t| t.id == turn_id) else { return };
        let combined = format!("{}{}", turn.answer, safe);
        let bounded = truncate_utf8_bytes(&combined, SIDE_MAX_ANSWER_BYTES).to_string();
        let added = bounded.get(turn.answer.len()..).unwrap_or("").to_string();
        if added.is_empty() {
            return;
        }
        turn.answer = bounded;
        self.sequence += 1;
        self.delta_chars += added.chars().count();
        self.deltas.push_back(SideDelta {
            sequence: self.sequence,
            turn_id: turn_id.to_string(),
            text: added,
        });
        self.revision += 1;
        self.bound();
    }

    fn snapshot(&self, cursor: Option<&Value>) -> Result<Value, (&'static str, &'static str)> {
        let mut after = self.dropped_through;
        if let Some(cursor_val) = cursor {
            let Some(c) = cursor_val.as_str() else {
                return Err(("invalid_input", "Malformed side conversation cursor."));
            };
            let Some((cid, seq_str)) = c.rsplit_once(':') else {
                return Err(("invalid_input", "Malformed side conversation cursor."));
            };
            if uuid::Uuid::parse_str(cid).is_err()
                || (seq_str != "0" && (seq_str.starts_with('0') || !seq_str.bytes().all(|b| b.is_ascii_digit())))
            {
                return Err(("invalid_input", "Malformed side conversation cursor."));
            }
            if cid != self.id {
                return Err(("resource_gone", "Side conversation cursor belongs to another conversation."));
            }
            let Ok(seq) = seq_str.parse::<u64>() else {
                return Err(("invalid_input", "Malformed side conversation cursor."));
            };
            if seq > self.sequence {
                return Err(("invalid_input", "Side conversation cursor is ahead of the stream."));
            }
            if seq < self.dropped_through {
                return Err(("resource_gone", "Side conversation cursor has expired; omit cursor to recover the snapshot."));
            }
            after = seq;
        }
        let turns: Vec<Value> = self
            .turns
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "question": t.question,
                    "answer": t.answer,
                    "status": t.status,
                    "cleanup": t.cleanup,
                })
            })
            .collect();
        let deltas: Vec<Value> = self
            .deltas
            .iter()
            .filter(|d| d.sequence > after)
            .map(|d| {
                json!({
                    "turnId": d.turn_id,
                    "text": d.text,
                    "cursor": self.cursor_str(d.sequence),
                })
            })
            .collect();
        Ok(json!({
            "id": self.id,
            "generation": self.generation,
            "revision": self.revision,
            "turns": turns,
            "deltas": deltas,
            "nextCursor": self.cursor_str(self.sequence),
            "deltasTruncated": cursor.is_none() && self.dropped_through > 0,
        }))
    }
}

// ============================================================================
// 7. Operator Controls (`operator-controls.ts`, C69/C70/Q39, #7737)
// ============================================================================

const OPERATOR_MAX_INPUT_CHARS: usize = 65_536;
const OPERATOR_MAX_OUTPUT_CHARS: usize = 16_384;
const OPERATOR_MAX_DELTA_CHUNKS: usize = 128;
const OPERATOR_MAX_OPERATIONS: usize = 32;

#[derive(Clone)]
enum OperatorHandle {
    Bash(crate::user_bash::BashHandle),
    Cancel(Cancel),
}

impl OperatorHandle {
    fn cancel(&self) {
        match self {
            OperatorHandle::Bash(h) => h.cancel(),
            OperatorHandle::Cancel(c) => c.cancel(),
        }
    }
}

struct OperatorExec {
    operation_id: String,
    session_generation: u64,
    kind: &'static str,
    exclude_from_context: bool,
    status: &'static str,
    terminal: bool,
    output: String,
    output_truncated: bool,
    exit_code: Option<i64>,
    signal: Option<String>,
    error: Option<(&'static str, &'static str)>,
    deltas: VecDeque<(u64, String)>,
    delta_chars: usize,
    cursor: u64,
    oldest_cursor: u64,
    deltas_truncated: bool,
    cancel_requested: bool,
    handle: Option<OperatorHandle>,
}

impl OperatorExec {
    fn snapshot_json(&self, is_active: bool) -> Value {
        let mut obj = object(json!({
            "operationId": self.operation_id,
            "sessionGeneration": self.session_generation,
            "kind": self.kind,
            "excludeFromContext": self.exclude_from_context,
            "status": self.status,
            "terminal": self.terminal,
            "controls": {
                "cancel": !self.terminal && is_active && !self.cancel_requested,
            },
            "output": self.output,
            "outputTruncated": self.output_truncated,
        }));
        if let Some(code) = self.exit_code {
            obj.insert("exitCode".into(), json!(code));
        }
        if let Some(sig) = &self.signal {
            obj.insert("signal".into(), json!(truncate_chars(sig, 128)));
        }
        if let Some((code, msg)) = self.error {
            obj.insert("error".into(), json!({"code": code, "message": msg}));
        }
        Value::Object(obj)
    }

    fn push_chunk(&mut self, text: &str) {
        if self.terminal || text.is_empty() {
            return;
        }
        self.cursor += 1;
        let retained = tail_chars(text, OPERATOR_MAX_OUTPUT_CHARS);
        if retained.len() != text.len() {
            self.oldest_cursor = self.cursor;
            self.deltas_truncated = true;
        }
        let retained_chars = retained.chars().count();
        self.deltas.push_back((self.cursor, retained.clone()));
        self.delta_chars += retained_chars;
        while self.deltas.len() > OPERATOR_MAX_DELTA_CHUNKS || self.delta_chars > OPERATOR_MAX_OUTPUT_CHARS {
            if let Some((removed_cur, removed_txt)) = self.deltas.pop_front() {
                self.delta_chars = self.delta_chars.saturating_sub(removed_txt.chars().count());
                self.oldest_cursor = self.oldest_cursor.max(removed_cur);
                self.deltas_truncated = true;
            } else {
                break;
            }
        }
        let combined = format!("{}{}", self.output, retained);
        let combined_chars = combined.chars().count();
        if text.len() > retained.len() || combined_chars > OPERATOR_MAX_OUTPUT_CHARS {
            self.output_truncated = true;
        }
        self.output = tail_chars(&combined, OPERATOR_MAX_OUTPUT_CHARS);
    }
}

#[derive(Default)]
pub(super) struct OperatorState {
    operations: HashMap<String, OperatorExec>,
    order: VecDeque<String>,
    active_id: Option<String>,
    generation: u64,
}

fn parse_operator_command(input: &Map<String, Value>) -> Result<(&'static str, String, bool), (&'static str, &'static str)> {
    const INVALID: (&str, &str) = ("invalid_input", "Invalid operator input. Only the documented parameters are accepted.");
    if !exact_keys(input, &["text"], &[]) {
        return Err(INVALID);
    }
    let Some(text) = input.get("text").and_then(Value::as_str) else {
        return Err(INVALID);
    };
    if text.chars().count() > OPERATOR_MAX_INPUT_CHARS || text.contains('\0') {
        return Err(INVALID);
    }
    let trimmed = text.trim();
    let (kind, exclude, rest) = if let Some(r) = trimmed.strip_prefix("!!") {
        ("bash", true, r)
    } else if let Some(r) = trimmed.strip_prefix('!') {
        ("bash", false, r)
    } else if let Some(r) = trimmed.strip_prefix("$$") {
        ("python", true, r)
    } else if let Some(r) = trimmed.strip_prefix('$') {
        ("python", false, r)
    } else {
        return Err(INVALID);
    };
    let source = rest.trim();
    if source.is_empty() {
        return Err(INVALID);
    }
    Ok((kind, source.to_string(), exclude))
}

impl OperatorState {
    pub(super) fn is_running(&self) -> bool {
        self.active_id.is_some()
    }

    pub(super) fn is_python_running(&self) -> bool {
        self.active_id
            .as_deref()
            .and_then(|id| self.operations.get(id))
            .is_some_and(|op| op.kind == "python" && !op.terminal)
    }

    pub(super) fn is_bash_running(&self) -> bool {
        self.active_id
            .as_deref()
            .and_then(|id| self.operations.get(id))
            .is_some_and(|op| op.kind == "bash" && !op.terminal)
    }

    pub(super) fn on_chunk(&mut self, op_id: &str, chunk: &str) {
        if self.active_id.as_deref() != Some(op_id) {
            return;
        }
        if let Some(op) = self.operations.get_mut(op_id) {
            op.push_chunk(chunk);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_done(
        &mut self,
        op_id: &str,
        output: String,
        exit_code: Option<i64>,
        signal: Option<String>,
        cancelled: bool,
        truncated: bool,
        failed: bool,
    ) {
        if self.active_id.as_deref() == Some(op_id) {
            self.active_id = None;
        }
        if let Some(op) = self.operations.get_mut(op_id) {
            op.output = tail_chars(&output, OPERATOR_MAX_OUTPUT_CHARS);
            op.output_truncated |= truncated || output.chars().count() > OPERATOR_MAX_OUTPUT_CHARS;
            op.exit_code = exit_code;
            op.signal = signal;
            op.handle = None;
            op.terminal = true;
            if failed {
                op.status = "failed";
                op.error = Some(("backend_failure", "The session executor failed. Successful completion was not proven."));
            } else if cancelled {
                op.status = "cancelled";
            } else {
                op.status = "completed";
            }
        }
    }
}

// ============================================================================
// 8. Activity & MCP Controls (`activity-controls.ts`, Q40-Q42, C72-C79)
// ============================================================================

const ACTIVITY_MAX_ENTRIES: usize = 100;
const ACTIVITY_MAX_FIELD_CHARS: usize = 1024;
const ACTIVITY_MAX_MESSAGE_CHARS: usize = 16_384;

#[derive(Clone, PartialEq, Eq)]
struct ActivityTarget {
    kind: &'static str,
    id: String,
    generation: String,
}

#[derive(Default)]
pub(super) struct ActivityState {
    references: HashMap<String, ActivityTarget>,
    mcp_references: HashMap<String, String>,
    snapshot_ack: Option<(String, String)>,
    acknowledged_revision: Option<String>,
}

fn validate_ref_input(input: &Map<String, Value>, allow_message: bool) -> Result<(String, Option<String>), (&'static str, &'static str)> {
    const INVALID: (&str, &str) = ("invalid_input", "SDK activity control: invalid_input");
    let optional: &[&str] = if allow_message { &["message"] } else { &[] };
    if !exact_keys(input, &["ref"], optional) {
        return Err(INVALID);
    }
    let Some(r) = input.get("ref").and_then(Value::as_str) else {
        return Err(INVALID);
    };
    if r.is_empty() || r.len() > 128 {
        return Err(INVALID);
    }
    let msg = match input.get("message") {
        None => None,
        Some(Value::String(s)) if s.chars().count() <= ACTIVITY_MAX_MESSAGE_CHARS => Some(s.clone()),
        Some(_) => return Err(INVALID),
    };
    Ok((r.to_string(), msg))
}

fn redact_activity_field(value: &str, secrets: &[String]) -> String {
    let safe = redact_with_secrets(value.to_string(), secrets, "[REDACTED]");
    truncate_chars(&safe, ACTIVITY_MAX_FIELD_CHARS)
}

// ============================================================================
// 9. Scoped Preferences (`preference-controls.ts`, Q35, C61-C64)
// ============================================================================

const AGENT_ROLES: [&str; 4] = ["executor", "planner", "critic", "architect"];
const UNSAFE_KEYS: [&str; 3] = ["__proto__", "constructor", "prototype"];

fn validate_preference_value(value: &Value, depth: usize) -> Result<(), (&'static str, &'static str)> {
    if depth > 16 {
        return Err(("invalid_input", "Invalid preference control input."));
    }
    match value {
        Value::Null | Value::Bool(_) => Ok(()),
        Value::Number(n) => {
            if n.as_f64().is_some_and(f64::is_finite) {
                Ok(())
            } else {
                Err(("invalid_input", "Invalid preference control input."))
            }
        }
        Value::String(s) => {
            if secret_value_regex().is_some_and(|re| re.is_match(s)) {
                Err(("secret_field_forbidden", "Secret values are not accepted by preference controls."))
            } else {
                Ok(())
            }
        }
        Value::Array(items) => {
            if items.len() > 4096 {
                return Err(("invalid_input", "Invalid preference control input."));
            }
            for item in items {
                validate_preference_value(item, depth + 1)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            if map.len() > 4096 {
                return Err(("invalid_input", "Invalid preference control input."));
            }
            for (k, v) in map {
                if k.split('.').any(|part| UNSAFE_KEYS.contains(&part)) {
                    return Err(("invalid_input", "Invalid preference control input."));
                }
                if is_secret_config_key(k) {
                    return Err(("secret_field_forbidden", "Secret fields are not accepted by preference controls."));
                }
                validate_preference_value(v, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn validate_project_config_path(cwd: &Path, global_path: &Path) -> Result<PathBuf, (&'static str, &'static str)> {
    const INVALID: (&str, &str) = ("invalid_input", "Invalid preference control input.");
    let dir = cwd.join(".gjc");
    let canonical_dir = match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(INVALID);
            }
            fs::canonicalize(&dir).map_err(|_| INVALID)?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::canonicalize(cwd).map_err(|_| INVALID)?.join(".gjc")
        }
        Err(_) => return Err(INVALID),
    };
    let config_path = dir.join("config.yml");
    match fs::symlink_metadata(&config_path) {
        Ok(meta) if meta.file_type().is_symlink() => return Err(INVALID),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(INVALID),
    }
    if let (Some(gparent), Some(gname)) = (global_path.parent(), global_path.file_name())
        && let Ok(real_gparent) = fs::canonicalize(gparent)
        && canonical_dir.join("config.yml") == real_gparent.join(gname)
    {
        return Err(INVALID);
    }
    Ok(config_path)
}

fn set_nested_yaml_value(cur: &mut Value, parts: &[&str], value: Value) {
    let Some((&head, tail)) = parts.split_first() else { return };
    if !cur.is_object() {
        *cur = Value::Object(Map::new());
    }
    let Some(map) = cur.as_object_mut() else { return };
    if tail.is_empty() {
        map.insert(head.to_string(), value);
    } else {
        let next = map.entry(head.to_string()).or_insert_with(|| Value::Object(Map::new()));
        set_nested_yaml_value(next, tail, value);
    }
}

fn write_yaml_config_patch(file: &Path, patch: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut root = match fs::read_to_string(file) {
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => Value::Object(o),
            Ok(Value::Null) => Value::Object(Map::new()),
            _ => return Err("Cannot change settings while config.yml has invalid YAML syntax.".into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => return Err(e.to_string()),
    };
    for (path_key, value) in patch {
        let parts: Vec<&str> = path_key.split('.').collect();
        set_nested_yaml_value(&mut root, &parts, value.clone());
    }
    let body = gjc_session::settings_write::stringify(&root);
    let tmp = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, file).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

// ============================================================================
// 10. Secure-Local Authorization & Provider Setup (`#8188-#8191`, `#8285`)
// ============================================================================

#[derive(Clone)]
struct AuthFlowRecord {
    id: String,
    provider: String,
    status: &'static str,
    error: Option<&'static str>,
    error_code: Option<&'static str>,
}

#[derive(Clone)]
struct ImportCandidate {
    id: String,
    source: String,
    provider: String,
    credential_type: &'static str,
    label: String,
    data: Value,
}

#[derive(Default)]
pub(super) struct AuthSetupState {
    flows: HashMap<String, AuthFlowRecord>,
    active_flow_id: Option<String>,
    imports: HashMap<String, ImportCandidate>,
}

const ENDPOINT_PROVIDERS: &[&str] = &[
    "azure-openai",
    "cloudflare-ai-gateway",
    "litellm",
    "lm-studio",
    "ollama",
    "llama.cpp",
    "vllm",
    "sglang",
    "omlx",
    "rapid-mlx",
];

fn valid_provider_id_syntax(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(&first) = bytes.first() else { return false };
    first.is_ascii_alphanumeric()
        && bytes.len() <= 128
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_custom_provider_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(&first) = bytes.first() else { return false };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.len() <= 64
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f))
}

fn validate_endpoint_url(raw: &str, rule: &str) -> Result<String, (&'static str, &'static str)> {
    let parsed = url::Url::parse(raw)
        .map_err(|_| ("invalid_input", "Enter a full address, such as https://example.com/v1."))?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.scheme(), "http" | "https")
    {
        return Err(("invalid_input", "Enter an address that starts with http:// or https://, without a user name or password."));
    }
    if parsed.fragment().is_some() || raw.contains('#') {
        return Err(("invalid_input", "Remove the # part from the address."));
    }
    if parsed.query().is_some() || raw.contains('?') {
        return Err(("invalid_input", "Remove the ? part from the address."));
    }
    let host = parsed.host_str().unwrap_or("");
    let direct_loopback = is_direct_loopback_host(host);
    if rule == "loopback" && !is_loopback_host(host) {
        return Err(("invalid_input", "This provider runs on this computer; use a localhost address."));
    }
    if rule == "https" && parsed.scheme() != "https" {
        return Err(("invalid_input", "The address must use https."));
    }
    if parsed.scheme() == "http" && !direct_loopback {
        return Err(("invalid_input", "The address must use https unless it is on this computer."));
    }
    Ok(raw.to_string())
}

fn display_url_safe(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && !raw.contains(['?', '#', '@'])
    {
        return Some(raw.to_string());
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        return None;
    }
    let path = parsed.path();
    Some(if path == "/" { origin } else { format!("{origin}{path}") })
}

fn endpoint_origin(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let origin = parsed.origin().ascii_serialization();
    (origin != "null").then_some(origin)
}

fn read_models_yml_root(path: &Path) -> Result<Map<String, Value>, (&'static str, &'static str)> {
    match fs::read_to_string(path) {
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => Ok(o),
            Ok(Value::Null) => Ok(Map::new()),
            _ => Err(("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(_) => Err(("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.")),
    }
}

fn write_models_yml_atomic(path: &Path, root: &Map<String, Value>) -> Result<(), (&'static str, &'static str)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|_| ("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed."))?;
    }
    let body = gjc_session::settings_write::stringify(&Value::Object(root.clone()));
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, body)
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|_| {
            let _ = fs::remove_file(&tmp);
            ("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.")
        })
}

fn env_var_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn endpoint_env_and_default(provider: &str) -> (Option<String>, Option<&'static str>, &'static str, bool, Option<&'static str>) {
    // (env_url, default_base_url, url_rule, env_first, keyless: Option<"anywhere"|"loopback">)
    match provider {
        "azure-openai" => {
            let env = env_var_non_empty("AZURE_OPENAI_BASE_URL").or_else(|| {
                env_var_non_empty("AZURE_OPENAI_RESOURCE_NAME")
                    .map(|r| format!("https://{r}.openai.azure.com/openai/v1"))
            });
            (env, None, "https", true, None)
        }
        "cloudflare-ai-gateway" => (env_var_non_empty("CLOUDFLARE_AI_GATEWAY_BASE_URL"), None, "https", false, None),
        "litellm" => (env_var_non_empty("LITELLM_BASE_URL"), Some("http://localhost:4000/v1"), "https-or-loopback", false, None),
        "lm-studio" => (env_var_non_empty("LM_STUDIO_BASE_URL"), Some("http://127.0.0.1:1234/v1"), "https-or-loopback", false, None),
        "ollama" => (env_var_non_empty("OLLAMA_BASE_URL"), Some("http://127.0.0.1:11434"), "https-or-loopback", false, Some("anywhere")),
        "llama.cpp" => (env_var_non_empty("LLAMA_CPP_BASE_URL"), Some("http://127.0.0.1:8080"), "https-or-loopback", false, Some("anywhere")),
        "vllm" => (env_var_non_empty("VLLM_BASE_URL"), Some("http://127.0.0.1:8000/v1"), "https-or-loopback", false, Some("loopback")),
        "sglang" => (env_var_non_empty("SGLANG_BASE_URL"), Some("http://127.0.0.1:30000/v1"), "https-or-loopback", false, Some("loopback")),
        "omlx" => (env_var_non_empty("OMLX_BASE_URL"), Some("http://127.0.0.1:8080/v1"), "loopback", false, None),
        "rapid-mlx" => (env_var_non_empty("RAPID_MLX_BASE_URL"), Some("http://localhost:8000/v1"), "loopback", false, None),
        _ => (None, None, "https-or-loopback", false, None),
    }
}

fn decompose_endpoint_values(provider: &str, base_url: &str) -> Map<String, Value> {
    let mut out = Map::new();
    match provider {
        "azure-openai" => {
            if let Some(rest) = base_url.strip_prefix("https://")
                && let Some((res, tail)) = rest.split_once(".openai.azure.com/openai/v1")
                && (tail.is_empty() || tail == "/")
                && !res.is_empty()
            {
                out.insert("resourceName".into(), json!(res));
                return out;
            }
            out.insert("baseUrl".into(), json!(base_url));
        }
        "cloudflare-ai-gateway" => {
            if let Some(rest) = base_url.strip_prefix("https://gateway.ai.cloudflare.com/v1/") {
                let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
                if parts.len() == 3 && parts.get(2) == Some(&"anthropic") {
                    out.insert("accountId".into(), json!(parts[0]));
                    out.insert("gatewayId".into(), json!(parts[1]));
                    return out;
                }
            }
            out.insert("baseUrl".into(), json!(base_url));
        }
        _ => {
            out.insert("baseUrl".into(), json!(base_url));
        }
    }
    out
}

fn compose_endpoint_url(provider: &str, values: &Map<String, Value>) -> Result<String, (&'static str, &'static str)> {
    match provider {
        "azure-openai" => {
            let res = values.get("resourceName").and_then(Value::as_str);
            let url = values.get("baseUrl").and_then(Value::as_str);
            if res.is_some() == url.is_some() {
                return Err(("invalid_input", "Give either an Azure resource name or an endpoint URL."));
            }
            if let Some(u) = url {
                return Ok(u.to_string());
            }
            let r = res.unwrap_or("");
            if r.is_empty() || r.len() > 63 || !r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err(("invalid_input", "The Azure resource name is malformed."));
            }
            Ok(format!("https://{r}.openai.azure.com/openai/v1"))
        }
        "cloudflare-ai-gateway" => {
            let acc = values.get("accountId").and_then(Value::as_str).unwrap_or("");
            let gw = values.get("gatewayId").and_then(Value::as_str).unwrap_or("");
            let ok_tok = |t: &str| {
                !t.is_empty() && t.len() <= 128 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            };
            if !ok_tok(acc) || !ok_tok(gw) {
                return Err(("invalid_input", "The account or gateway ID is malformed."));
            }
            Ok(format!("https://gateway.ai.cloudflare.com/v1/{acc}/{gw}/anthropic"))
        }
        _ => values
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(("invalid_input", "Enter the address.")),
    }
}

// ============================================================================
// 11. Revision Controls & Exact Session View Restore (`revision-controls.ts`, #7793)
// ============================================================================

#[allow(dead_code)] // Wave 3 `runtime.rs` exact session view restore hookup (#7793)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdkSessionView {
    pub session_id: String,
    pub leaf_entry_id: Option<String>,
}

#[allow(dead_code)] // Wave 3 `runtime.rs` exact session view restore hookup (#7793)
pub(crate) fn capture_session_view(session: &gjc_session::SessionManager, busy: bool) -> Result<SdkSessionView, (&'static str, &'static str)> {
    if busy {
        return Err(("busy", "Session is not idle for a prompt revision."));
    }
    let session_id = session.session_id().to_string();
    let leaf_entry_id = session.leaf_id().map(str::to_string);
    if let Some(leaf) = leaf_entry_id.as_deref()
        && session.entry(leaf).is_none()
    {
        return Err(("resource_gone", "The revision session or active branch has changed."));
    }
    Ok(SdkSessionView { session_id, leaf_entry_id })
}

#[allow(dead_code)] // Wave 3 `runtime.rs` exact session view restore hookup (#7793)
pub(crate) fn restore_session_view(
    session: &mut gjc_session::SessionManager,
    view: &SdkSessionView,
    busy: bool,
) -> Result<SdkSessionView, (&'static str, &'static str)> {
    if valid_revision_entry_id(&json!(&view.session_id)).is_none()
        || view.leaf_entry_id.as_deref().is_some_and(|l| valid_revision_entry_id(&json!(l)).is_none())
    {
        return Err(("invalid_input", "Revision requires valid session and prompt IDs, and either a selection or bounded text and images."));
    }
    if session.session_id() != view.session_id {
        return Err(("resource_gone", "The revision session or active branch has changed."));
    }
    if busy {
        return Err(("busy", "Session is not idle for a prompt revision."));
    }
    match view.leaf_entry_id.as_deref() {
        Some(leaf) => {
            if session.entry(leaf).is_none() {
                return Err(("resource_gone", "The revision session or active branch has changed."));
            }
            if session.leaf_id() != Some(leaf) {
                session
                    .branch(leaf)
                    .map_err(|_| ("resource_gone", "The revision session or active branch has changed."))?;
            }
        }
        None => {
            if session.leaf_id().is_some() {
                session.reset_leaf();
            }
        }
    }
    Ok(view.clone())
}

fn find_selection_leaf(entries: &[Arc<Value>], entry_id: &str, remembered: &HashMap<String, String>) -> String {
    if let Some(rem) = remembered.get(entry_id)
        && branch_to_leaf(entries, rem).iter().any(|e| e.get("id").and_then(Value::as_str) == Some(entry_id))
    {
        return rem.clone();
    }
    let mut visited = HashSet::new();
    let mut current = entry_id.to_string();
    while visited.insert(current.clone()) {
        let mut children: Vec<(usize, &Value)> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.get("parentId").and_then(Value::as_str) == Some(current.as_str()))
            .map(|(i, e)| (i, e.as_ref()))
            .collect();
        if children.is_empty() {
            break;
        }
        children.sort_by(|(ia, a), (ib, b)| {
            let ta = a.get("timestamp").and_then(Value::as_str).unwrap_or("");
            let tb = b.get("timestamp").and_then(Value::as_str).unwrap_or("");
            ta.cmp(tb).then_with(|| ia.cmp(ib))
        });
        let Some((_, newest)) = children.last() else { break };
        let Some(next_id) = newest.get("id").and_then(Value::as_str) else { break };
        current = next_id.to_string();
    }
    current
}

fn branch_to_leaf<'a>(entries: &'a [Arc<Value>], leaf_id: &str) -> Vec<&'a Value> {
    let by_id: HashMap<&str, &Value> = entries
        .iter()
        .filter_map(|e| Some((e.get("id")?.as_str()?, e.as_ref())))
        .collect();
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = Some(leaf_id);
    while let Some(id) = cursor {
        if !visited.insert(id) {
            break;
        }
        let Some(&entry) = by_id.get(id) else { break };
        chain.push(entry);
        cursor = entry.get("parentId").and_then(Value::as_str);
    }
    chain.reverse();
    chain
}

fn branch_has_assistant_after(entries: &[Arc<Value>], entry_id: &str, leaf_id: &str) -> bool {
    let branch = branch_to_leaf(entries, leaf_id);
    let Some(pos) = branch.iter().position(|e| e.get("id").and_then(Value::as_str) == Some(entry_id)) else {
        return false;
    };
    branch
        .get(pos + 1..)
        .unwrap_or(&[])
        .iter()
        .any(|e| e.get("type").and_then(Value::as_str) == Some("message") && e.pointer("/message/role").and_then(Value::as_str) == Some("assistant"))
}

// ============================================================================
// 12. Aggregated Wave-2 Controls State on `State`
// ============================================================================

pub(super) struct ControlsState {
    pub preflight: PreflightAdmissionLedger,
    pub diff: DiffState,
    pub side: SideState,
    pub operator: OperatorState,
    pub activity: ActivityState,
    pub auth_setup: AuthSetupState,
    /// 세션 역할별 모델 덮어쓰기(`model.role.set` / `model.roles.get`).
    pub role_overrides: HashMap<String, String>,
    /// 세션 범위 설정 덮어쓰기(`config.write` scope="session").
    pub session_config_overrides: Map<String, Value>,
    /// 현재 활성 모델 프로필 ID(`session.info`).
    pub active_profile: Option<String>,
    /// 기억해 둔 분기 리프(`session.revise` select 복원).
    pub remembered_leaves: HashMap<String, String>,
    /// `session.revise` 후 반영된 현재 리프(없으면 `entries.last()`).
    pub current_leaf: Option<String>,
    /// 이 세션이 보유 중인(또는 타 프로세스가 점유한) 소유권 거절 오버라이드(테스트·enforce 연동).
    pub held_owner: Option<gjc_sdk::client_controls::SessionHolder>,
    /// 일반 클라이언트 수 원자 카운터(`sdk_endpoint_attached_clients`).
    pub attached_counter: Arc<AtomicUsize>,
    /// 세션 수명 세대 카운터(composer/operator/side/session.info).
    pub session_generation: u64,
    /// 세션 생성 시각 ISO 문자열(`session.info.metadata.createdAt`).
    pub created_at: Option<String>,
}

impl Default for ControlsState {
    fn default() -> Self {
        Self {
            preflight: PreflightAdmissionLedger::default(),
            diff: DiffState::default(),
            side: SideState::default(),
            operator: OperatorState::default(),
            activity: ActivityState::default(),
            auth_setup: AuthSetupState::default(),
            role_overrides: HashMap::new(),
            session_config_overrides: Map::new(),
            active_profile: None,
            remembered_leaves: HashMap::new(),
            current_leaf: None,
            held_owner: None,
            attached_counter: Arc::new(AtomicUsize::new(0)),
            session_generation: 1,
            created_at: None,
        }
    }
}

// ============================================================================
// 13. Dispatch on `State` for Wave-2 queries & controls
// ============================================================================

impl State {
    pub(super) fn sync_attached_clients(&self) {
        let count = self.attached_clients();
        self.controls.attached_counter.store(count, Ordering::Release);
    }

    /// 옵저버 전용(`session_host_observer_v1`) 연결을 제외한 연결 수(`sdkEndpointAttachedClients`).
    pub(super) fn attached_clients(&self) -> usize {
        self.conns
            .values()
            .filter(|c| !c.caps.contains(SESSION_HOST_OBSERVER_CAPABILITY))
            .count()
    }

    /// `live_session` 거절 응답 생성.
    pub(super) fn check_live_session_refusal(&self, id: &str, operation: &str) -> Option<Value> {
        if !gjc_sdk::protocol::is_live_session_control(operation) {
            return None;
        }
        let holder = self.controls.held_owner.clone().or_else(|| {
            if gjc_session::ownership::live_session_ownership_mode() != gjc_session::ownership::SessionOwnershipMode::Enforce {
                return None;
            }
            match gjc_broker::ownership_probe::SessionOwnershipProbe::probe_by_id(&self.session_id) {
                gjc_broker::ownership_probe::OwnerProbeResult::Held(holder) => Some(holder),
                _ => None,
            }
        })?;
        let mut err = object(json!({
            "code": "live_session",
            "message": format!("Session {} is held by another live process.", self.session_id),
        }));
        let mut h = Map::new();
        h.insert("surface".into(), json!(holder.surface));
        h.insert("pid".into(), json!(holder.pid));
        err.insert("holder".into(), Value::Object(h));
        Some(json!({"type": "control_response", "id": id, "ok": false, "error": Value::Object(err)}))
    }

    /// Wave 2 조회(Q35..Q56) 처리. 이 모듈이 처리한 조회면 `Some(Value)` 반환.
    pub(super) fn controls_query(&mut self, id: &str, frame: &Map<String, Value>, name: &str) -> Option<Value> {
        let q = meta::query_id(name)?;
        if !matches!(
            q.as_str(),
            "Q35" | "Q36" | "Q37" | "Q38" | "Q39" | "Q40" | "Q41" | "Q42" | "Q43" | "Q44" | "Q45" | "Q46" | "Q47" | "Q48" | "Q49" | "Q50" | "Q55" | "Q56"
        ) {
            return None;
        }
        // 커서 거절 문구는 원본 `query/handlers.ts`와 1:1 일치.
        if frame.contains_key("cursor") {
            let msg = match q.as_str() {
                "Q35" => "Role observations do not accept cursors.",
                "Q36" | "Q37" | "Q38" | "Q50" => "Authorization queries do not accept cursors.",
                "Q55" | "Q56" => "Provider setup queries do not accept cursors.",
                "Q39" => "Use the operator output cursor in input.",
                "Q40" | "Q41" | "Q42" => "Activity observations do not accept resource cursors.",
                "Q43" | "Q44" | "Q45" => "Composer observations do not accept resource cursors.",
                "Q46" => "Use the side output cursor in input.",
                "Q47" | "Q48" | "Q49" => "Diff snapshots use file references, not resource cursors.",
                _ => "Query does not accept cursors.",
            };
            return Some(query_err(id, "invalid_input", msg));
        }
        let input = match frame.get("input") {
            None => Map::new(),
            Some(Value::Object(o)) => o.clone(),
            Some(_) => return Some(query_err(id, "invalid_input", "Invalid query input.")),
        };
        let res: Result<Value, (&str, String)> = match q.as_str() {
            "Q35" => self.query_model_roles(&input),
            "Q36" => self.query_auth_providers_status(&input),
            "Q37" => self.query_auth_status(&input),
            "Q38" => self.query_auth_read(&input),
            "Q50" => self.query_auth_accounts_list(&input),
            "Q55" => self.query_provider_presets_list(&input),
            "Q56" => self.query_provider_endpoint_get(&input),
            "Q39" => self.query_operator_read(&input),
            "Q40" => self.query_activity_snapshot(&input),
            "Q41" => self.query_activity_detail(&input),
            "Q42" => self.query_mcp_snapshot(&input),
            "Q43" => self.query_composer_catalog(&input),
            "Q44" => self.query_composer_complete(&input),
            "Q45" => self.query_session_info(&input),
            "Q46" => self.query_btw_read(&input),
            "Q47" => self.query_diff_scopes(&input),
            "Q48" => self.query_diff_summary(&input),
            "Q49" => self.query_diff_file(&input),
            _ => return None,
        };
        Some(match res {
            Ok(v) => client_query_result(id, v),
            Err((code, msg)) => query_err(id, code, &msg),
        })
    }

    /// Wave 2 제어(C61..C92) 처리. 이 모듈이 맡은 제어면 `true` 반환.
    pub(super) fn controls_control(&mut self, conn: &str, id: &str, operation: &str, frame: &Map<String, Value>) -> bool {
        let handled = matches!(
            operation,
            "model.role.set"
                | "model.select"
                | "model.profile.select"
                | "config.write"
                | "auth.start"
                | "auth.answer"
                | "auth.cancel"
                | "auth.apiKey.store"
                | "auth.accounts.remove"
                | "auth.import.discover"
                | "auth.import.apply"
                | "provider.preset.add"
                | "provider.custom.add"
                | "provider.endpoint.set"
                | "operator.execute"
                | "operator.cancel"
                | "activity.cancel"
                | "activity.pause"
                | "activity.resume"
                | "activity.delete"
                | "activity.acknowledge"
                | "mcp.suspend"
                | "mcp.resume"
                | "mcp.reconnect"
                | "btw.open"
                | "btw.submit"
                | "btw.cancel"
                | "btw.close"
                | "session.revise"
        );
        if !handled {
            return false;
        }
        if operation == "session.revise" {
            let input_opt = frame.get("input").and_then(Value::as_object);
            if !super::host_lifecycle::revise_authorized(self.meta.revise_capability.as_deref(), input_opt) {
                self.send(conn, &control_err(id, "operation_prohibited", "session.revise is available only through the Broker lifecycle service."));
                return true;
            }
        }
        let Some(input) = frame.get("input").and_then(Value::as_object) else {
            self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
            return true;
        };
        if let Some(refusal) = self.check_live_session_refusal(id, operation) {
            self.send(conn, &refusal);
            return true;
        }
        let res: Result<Value, (&str, String)> = match operation {
            "model.role.set" => self.ctrl_model_role_set(input),
            "model.select" => self.ctrl_model_select(input),
            "model.profile.select" => self.ctrl_model_profile_select(input),
            "config.write" => self.ctrl_config_write(input),
            "auth.start" => self.ctrl_auth_start(input),
            "auth.answer" => self.ctrl_auth_answer(input),
            "auth.cancel" => self.ctrl_auth_cancel(input),
            "auth.apiKey.store" => self.ctrl_auth_api_key_store(input),
            "auth.accounts.remove" => self.ctrl_auth_accounts_remove(input),
            "auth.import.discover" => self.ctrl_auth_import_discover(input),
            "auth.import.apply" => self.ctrl_auth_import_apply(input),
            "provider.preset.add" => self.ctrl_provider_preset_add(input),
            "provider.custom.add" => self.ctrl_provider_custom_add(input),
            "provider.endpoint.set" => self.ctrl_provider_endpoint_set(input),
            "operator.execute" => self.ctrl_operator_execute(input),
            "operator.cancel" => self.ctrl_operator_cancel(input),
            "activity.cancel" => self.ctrl_activity_operate(input, "cancel"),
            "activity.pause" => self.ctrl_activity_operate(input, "pause"),
            "activity.resume" => self.ctrl_activity_operate(input, "resume"),
            "activity.delete" => self.ctrl_activity_operate(input, "delete"),
            "activity.acknowledge" => self.ctrl_activity_acknowledge(input),
            "mcp.suspend" => self.ctrl_mcp_operate(input, "suspend"),
            "mcp.resume" => self.ctrl_mcp_operate(input, "resume"),
            "mcp.reconnect" => self.ctrl_mcp_operate(input, "reconnect"),
            "btw.open" => self.ctrl_btw_open(input),
            "btw.submit" => self.ctrl_btw_submit(input),
            "btw.cancel" => self.ctrl_btw_cancel(input),
            "btw.close" => self.ctrl_btw_close(input),
            "session.revise" => self.ctrl_session_revise(input),
            _ => return false,
        };
        match res {
            Ok(v) => self.send(conn, &control_ok(id, v)),
            Err((code, msg)) => self.send(conn, &control_err(id, code, &msg)),
        }
        true
    }

    // ---- Diff queries ----

    fn query_diff_scopes(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "Invalid diff observation parameters.".into()));
        }
        Ok(json!({
            "scopes": [{"id": "working-tree", "label": "Working tree (staged, unstaged, and untracked)"}]
        }))
    }

    fn query_diff_summary(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["scope"], &[]) || input.get("scope").and_then(Value::as_str) != Some("working-tree") {
            return Err(("invalid_input", "Invalid diff observation parameters.".into()));
        }
        let secrets = collect_stored_secrets(self.meta.paths.as_ref());
        let cwd = PathBuf::from(&self.session_cwd);
        self.controls.diff.summary(&cwd, &secrets).map_err(|(c, m)| (c, m.to_string()))
    }

    fn query_diff_file(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["ref"], &[]) {
            return Err(("invalid_input", "Invalid diff observation parameters.".into()));
        }
        let Some(r) = input.get("ref").and_then(Value::as_str) else {
            return Err(("invalid_input", "Invalid diff observation parameters.".into()));
        };
        if r.len() > 128 {
            return Err(("invalid_input", "Invalid diff observation parameters.".into()));
        }
        let Some(row) = self.controls.diff.files.get(r) else {
            return Err(("stale_ref", "The diff file reference is no longer available.".into()));
        };
        Ok(json!({
            "ref": r,
            "id": row.id,
            "path": row.path,
            "body": row.body,
            "status": row.status,
            "truncated": row.truncated,
            "withheld": row.withheld,
        }))
    }

    // ---- Composer & session.info queries ----

    fn build_composer_commands(&self) -> (Vec<Value>, bool) {
        let mut seen = HashSet::new();
        let mut commands: Vec<Value> = Vec::new();
        let mut total = 0usize;
        for &(name, desc) in BUILTIN_SLASH_COMMANDS {
            if !display_safe_command_name(name) || !seen.insert(name.to_string()) {
                continue;
            }
            total += 1;
            if commands.len() < COMPOSER_MAX_COMMANDS {
                commands.push(json!({
                    "name": name,
                    "label": format!("/{name}"),
                    "description": sanitize_single_line(desc, 1024),
                    "source": "builtin",
                }));
            }
        }
        for skill in &self.meta.skills {
            if !display_safe_command_name(&skill.name) || !seen.insert(skill.name.clone()) {
                continue;
            }
            total += 1;
            if commands.len() < COMPOSER_MAX_COMMANDS {
                let mut item = object(json!({
                    "name": skill.name,
                    "label": format!("/{}", skill.name),
                    "source": "skill",
                }));
                let desc = sanitize_single_line(&skill.description, 1024);
                if !desc.is_empty() {
                    item.insert("description".into(), json!(desc));
                }
                commands.push(Value::Object(item));
            }
        }
        let truncated = total > commands.len();
        (commands, truncated)
    }

    fn query_composer_catalog(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        }
        let (commands, truncated) = self.build_composer_commands();
        Ok(json!({
            "sessionGeneration": self.controls.session_generation,
            "commands": commands,
            "truncated": truncated,
        }))
    }

    fn query_composer_complete(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["text", "cursor"], &[]) {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        }
        let Some(text) = input.get("text").and_then(Value::as_str) else {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        };
        if text.chars().count() > COMPOSER_MAX_TEXT_CHARS {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        }
        let Some(cursor_u64) = input.get("cursor").and_then(Value::as_u64) else {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        };
        let cursor = cursor_u64 as usize;
        let Some(byte_cursor) = utf16_offset_to_byte(text, cursor) else {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        };
        let before = text.get(..byte_cursor).unwrap_or("");
        let after = text.get(byte_cursor..).unwrap_or("");
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = before.get(line_start..).unwrap_or("");

        let mut items = Vec::new();
        let mut truncated = false;

        // Slash command prefix at line start
        let trimmed = line.trim_start();
        if let Some(prefix) = trimmed.strip_prefix('/')
            && !prefix.contains([' ', '\t'])
        {
            let leading_ws = line.len() - trimmed.len();
            let token_start = line_start + leading_ws;
            let (catalog, _) = self.build_composer_commands();
            let needle = prefix.to_ascii_lowercase();
            let mut matched = 0usize;
            for cmd in catalog {
                let name = cmd.get("name").and_then(Value::as_str).unwrap_or("");
                if name.to_ascii_lowercase().starts_with(&needle) {
                    matched += 1;
                    if items.len() >= COMPOSER_MAX_COMPLETIONS {
                        truncated = true;
                        break;
                    }
                    let inserted = format!("/{name} ");
                    let replaced = format!("{}{inserted}{after}", text.get(..token_start).unwrap_or(""));
                    let new_cursor = text.get(..token_start).unwrap_or("").encode_utf16().count() + inserted.encode_utf16().count();
                    let mut entry = object(json!({
                        "value": name,
                        "label": format!("/{name}"),
                        "text": replaced,
                        "cursor": new_cursor,
                    }));
                    if let Some(desc) = cmd.get("description") {
                        entry.insert("description".into(), desc.clone());
                    }
                    items.push(Value::Object(entry));
                }
            }
            let _ = matched;
        } else if let Some(at_pos) = line.rfind('@') {
            let valid_before = at_pos == 0 || line.as_bytes().get(at_pos - 1).is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'='));
            let query = line.get(at_pos + 1..).unwrap_or("");
            if valid_before && !query.contains([' ', '\t']) {
                let token_start = line_start + at_pos;
                let cwd = Path::new(&self.session_cwd);
                if let Ok(read_dir) = fs::read_dir(cwd) {
                    let mut names: Vec<String> = read_dir
                        .filter_map(Result::ok)
                        .filter_map(|e| e.file_name().into_string().ok())
                        .filter(|n| !n.starts_with('.') && !is_sensitive_path(n))
                        .filter(|n| n.to_ascii_lowercase().starts_with(&query.to_ascii_lowercase()))
                        .collect();
                    names.sort();
                    if names.len() > COMPOSER_MAX_COMPLETIONS {
                        truncated = true;
                        names.truncate(COMPOSER_MAX_COMPLETIONS);
                    }
                    for name in names {
                        let inserted = format!("@{name} ");
                        let replaced = format!("{}{inserted}{after}", text.get(..token_start).unwrap_or(""));
                        let new_cursor = text.get(..token_start).unwrap_or("").encode_utf16().count() + inserted.encode_utf16().count();
                        items.push(json!({
                            "value": name,
                            "label": name,
                            "text": replaced,
                            "cursor": new_cursor,
                        }));
                    }
                }
            }
        }

        Ok(json!({
            "sessionGeneration": self.controls.session_generation,
            "items": items,
            "truncated": truncated,
        }))
    }

    fn query_session_info(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "Invalid composer observation parameters.".into()));
        }
        let secrets = collect_stored_secrets(self.meta.paths.as_ref());
        let steer = lock(&self.steer);
        let queued_messages = steer.queue.iter().filter(|i| i.seq != 0).count() + steer.follow.len() + self.queue.len();
        drop(steer);

        let entries = self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut user_messages = 0u64;
        let mut assistant_messages = 0u64;
        let mut tool_calls = 0u64;
        let mut tool_results = 0u64;
        for entry in entries.iter() {
            if entry.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            let Some(msg) = entry.get("message") else { continue };
            match msg.get("role").and_then(Value::as_str) {
                Some("user") => user_messages += 1,
                Some("assistant") => {
                    assistant_messages += 1;
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        tool_calls += blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("toolCall")).count() as u64;
                    }
                }
                Some("toolResult") => tool_results += 1,
                _ => {}
            }
        }
        drop(entries);

        let total_messages = user_messages + assistant_messages + tool_results;
        let [u_in, u_out, u_cr, u_cw, u_prem, u_cost] = self.usage;
        let total_toks = u_in + u_out + u_cr + u_cw;
        let has_positive_usage = total_toks > 0.0 || u_cost > 0.0 || u_prem > 0.0;
        let usage_block = |source: &str, note: &str| -> Value {
            if !has_positive_usage {
                return json!({
                    "available": false,
                    "reason": "No usable positive usage is available; SDK zero defaults or invalid values do not establish measured usage or cost.",
                });
            }
            json!({
                "available": true,
                "source": source,
                "note": note,
                "tokens": {
                    "input": js_number(u_in),
                    "output": js_number(u_out),
                    "cacheRead": js_number(u_cr),
                    "cacheWrite": js_number(u_cw),
                    "total": js_number(total_toks),
                },
                "premiumRequests": if u_prem > 0.0 { js_number(u_prem) } else { Value::Null },
                "cost": {
                    "amount": if u_cost > 0.0 { js_number(u_cost) } else { Value::Null },
                    "source": "sdk_recorded_cost",
                    "reason": if u_cost > 0.0 {
                        "SDK-recorded cost may be model-priced or partial; it is not actual billed cost."
                    } else {
                        "The SDK does not establish pricing provenance for a zero or missing cost; cost is unknown."
                    },
                },
            })
        };

        let recorded_totals = usage_block(
            "transcript_aggregate",
            "SDK aggregate of recorded assistant and task usage across the transcript, including inactive branches; excludes live partials and may include legacy defaults or partial/error turns. Not proof of a disk flush or complete billing.",
        );
        let active_totals = usage_block(
            "active_messages",
            "SDK totals over active in-memory messages, including task usage and partial/error turns; excludes the streaming partial and compacted or inactive history. Not complete session billing.",
        );
        let live_progress = json!({
            "available": false,
            "reason": "No provisional live stream counters are available.",
        });

        let streaming = self.active.is_some();
        let bash_running = self.meta.bash.is_running() || self.controls.operator.is_bash_running();
        let python_running = self.controls.operator.is_python_running();
        let compacting = self.flow.jobs.iter().any(|j| matches!(j, flow::Job::Compact { .. }));
        let retrying = self.active.as_ref().is_some_and(|a| a.retry_gate.is_pending());
        let run_state = if compacting {
            "compacting"
        } else if retrying {
            "retrying"
        } else if streaming || bash_running || python_running {
            "running"
        } else {
            "idle"
        };
        let running_jobs = self.flow.hub.snapshot().get("running").and_then(Value::as_array).map_or(0, Vec::len);
        let avail_tools = self.meta.toolset.as_ref().map(|t| t.all_names().len());

        let context = if let Some(obj) = self.flow.usage.as_object() {
            let tokens = obj.get("tokens").cloned().unwrap_or(Value::Null);
            let window = obj.get("contextWindow").cloned().unwrap_or(Value::Null);
            let percent = obj.get("percent").cloned().unwrap_or(Value::Null);
            let source = obj.get("source").and_then(Value::as_str).unwrap_or("unknown");
            json!({
                "tokens": tokens,
                "contextWindow": window,
                "percent": percent,
                "source": source,
                "note": "SDK context usage snapshot.",
            })
        } else {
            json!({
                "tokens": null,
                "contextWindow": null,
                "percent": null,
                "source": "unknown",
                "note": "Current context usage is unavailable: no usable model context window or SDK estimate.",
            })
        };

        let mut info = object(json!({
            "sessionId": self.session_id,
            "sessionGeneration": self.controls.session_generation,
            "cwd": self.session_cwd,
            "thinkingLevel": self.meta.thinking,
            "streaming": streaming,
            "bashRunning": bash_running,
            "pythonRunning": python_running,
            "queuedMessages": queued_messages,
            "metadata": {
                "createdAt": self.controls.created_at,
                "persisted": true,
            },
            "hud": {
                "branch": git_branch_label(&self.session_cwd),
                "jobs": running_jobs,
                "tokensPerSecond": null,
                "version": env!("CARGO_PKG_VERSION"),
            },
            "run": {
                "state": run_state,
                "streaming": streaming,
                "bashRunning": bash_running,
                "pythonRunning": python_running,
                "compacting": compacting,
                "retrying": retrying,
                "postPromptWork": false,
                "queuedMessages": queued_messages,
            },
            "tools": {
                "available": avail_tools,
                "pending": 0,
                "calls": tool_calls,
                "results": tool_results,
            },
            "recordedTotals": recorded_totals,
            "activeTotals": active_totals,
            "liveProgress": live_progress,
            "accountQuota": {"available": false, "reason": "Account quota is not available from this session surface."},
            "actualBilledCost": {"available": false, "reason": "Actual billed provider cost is not available from the SDK."},
            "context": context,
            "stats": {
                "userMessages": user_messages,
                "assistantMessages": assistant_messages,
                "toolCalls": tool_calls,
                "toolResults": tool_results,
                "totalMessages": total_messages,
                "tokens": {
                    "input": js_number(u_in),
                    "output": js_number(u_out),
                    "cacheRead": js_number(u_cr),
                    "cacheWrite": js_number(u_cw),
                    "total": js_number(total_toks),
                },
                "premiumRequests": js_number(u_prem),
                "cost": js_number(u_cost),
            },
        }));
        if let Some(title) = &self.title {
            let safe_title = redact_with_secrets(sanitize_single_line(title, 256), &secrets, "[REDACTED]");
            info.insert("name".into(), json!(safe_title));
        }
        if let Some(model) = self.current_model() {
            info.insert(
                "model".into(),
                json!({
                    "provider": model.provider,
                    "id": model.id,
                    "name": model.name,
                    "contextWindow": model.context_window,
                }),
            );
        }
        if let Some(profile) = &self.controls.active_profile {
            info.insert("modelProfile".into(), json!(profile));
        }
        Ok(Value::Object(info))
    }

    // ---- Side Conversations (`btw.open/submit/cancel/close/read`) ----

    fn start_side_turn(&mut self, question_val: &Value) -> Result<(), (&'static str, String)> {
        let Some(question) = question_val.as_str() else {
            return Err(("invalid_input", "Side question must be nonempty and within its UTF-8 limit.".into()));
        };
        if question.trim().is_empty() || question.len() > SIDE_MAX_QUESTION_BYTES {
            return Err(("invalid_input", "Side question must be nonempty and within its UTF-8 limit.".into()));
        }
        let secrets = collect_stored_secrets(self.meta.paths.as_ref());
        let Some(conv) = self.controls.side.conversation.as_mut() else {
            return Err(("resource_gone", "Side conversation is no longer available.".into()));
        };
        if conv.active_turn_id.is_some() {
            return Err(("busy", "A side question is still running.".into()));
        }
        for s in secrets {
            if !conv.secrets.contains(&s) {
                conv.secrets.push(s);
            }
        }
        let redacted_q = truncate_utf8_bytes(&redact_with_secrets(question.to_string(), &conv.secrets, "«redacted»"), SIDE_MAX_QUESTION_BYTES).to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let conv_id = conv.id.clone();
        let exchanges = conv.exchanges.clone();
        let cancel = Cancel::new();
        conv.turns.push(SideTurn {
            id: turn_id.clone(),
            question: redacted_q,
            answer: String::new(),
            status: "running",
            cleanup: "pending",
        });
        conv.active_turn_id = Some(turn_id.clone());
        conv.active_cancel = Some(cancel.clone());
        conv.revision += 1;
        conv.bound();

        let seam = self.flow.btw.clone();
        let tx = self.meta.bash.tx.clone();
        if let (Some(seam), Some(tx), Ok(handle)) = (seam, tx, tokio::runtime::Handle::try_current()) {
            let entries = self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let history = btw::project_visible_text(&entries, self.active.is_some());
            let (seam, context) = btw::build_request(seam, &history, &exchanges, question, &self.session_id);
            let raw_question = question.to_string();
            let tid_for_delta = turn_id.clone();
            let cid_for_delta = conv_id.clone();
            let tx_delta = tx.clone();
            handle.spawn(async move {
                let res = btw::ask(seam, context, cancel.clone(), |delta| {
                    let _ = tx_delta.send(Incoming::SideDelta {
                        conversation_id: cid_for_delta.clone(),
                        turn_id: tid_for_delta.clone(),
                        text: delta.to_string(),
                    });
                })
                .await;
                let cancelled = cancel.is_cancelled();
                match res {
                    Ok(reply) => {
                        let _ = tx.send(Incoming::SideDone {
                            conversation_id: conv_id,
                            turn_id,
                            question: raw_question,
                            reply: Some(reply),
                            cancelled,
                        });
                    }
                    Err(_) => {
                        let _ = tx.send(Incoming::SideDone {
                            conversation_id: conv_id,
                            turn_id,
                            question: raw_question,
                            reply: None,
                            cancelled,
                        });
                    }
                }
            });
        }
        Ok(())
    }

    pub(super) fn on_side_delta(&mut self, conversation_id: &str, turn_id: &str, text: &str) {
        let Some(conv) = self.controls.side.conversation.as_mut() else { return };
        if conv.id != conversation_id || conv.active_turn_id.as_deref() != Some(turn_id) {
            return;
        }
        conv.append_delta(turn_id, text);
    }

    pub(super) fn on_side_done(
        &mut self,
        conversation_id: &str,
        turn_id: &str,
        raw_question: &str,
        reply: Option<String>,
        cancelled: bool,
    ) {
        let Some(conv) = self.controls.side.conversation.as_mut() else { return };
        if conv.id != conversation_id || conv.active_turn_id.as_deref() != Some(turn_id) {
            return;
        }
        conv.active_turn_id = None;
        conv.active_cancel = None;
        let secrets = conv.secrets.clone();
        if let Some(turn) = conv.turns.iter_mut().find(|t| t.id == turn_id) {
            turn.cleanup = "settled";
            match reply {
                Some(ans) if !cancelled => {
                    turn.status = "completed";
                    turn.answer = truncate_utf8_bytes(&redact_with_secrets(ans.clone(), &secrets, "«redacted»"), SIDE_MAX_ANSWER_BYTES).to_string();
                    conv.exchanges.push((raw_question.to_string(), ans));
                    conv.exchanges = btw::bound_exchanges(std::mem::take(&mut conv.exchanges));
                }
                _ if cancelled => {
                    turn.status = "cancelled";
                }
                _ => {
                    turn.status = "failed";
                }
            }
        }
        conv.revision += 1;
        conv.bound();
    }

    fn ctrl_btw_open(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &[], &["question"]) {
            return Err(("invalid_input", "Unknown side conversation field.".into()));
        }
        if self.controls.side.conversation.is_some() {
            return Err(("busy", "Close the current side conversation before opening another.".into()));
        }
        let secrets = collect_stored_secrets(self.meta.paths.as_ref());
        let generation = self.controls.session_generation;
        self.controls.side.generation = generation;
        self.controls.side.conversation = Some(SideConversation {
            id: uuid::Uuid::new_v4().to_string(),
            generation,
            revision: 0,
            turns: Vec::new(),
            exchanges: Vec::new(),
            secrets,
            active_turn_id: None,
            active_cancel: None,
            deltas: VecDeque::new(),
            delta_chars: 0,
            sequence: 0,
            dropped_through: 0,
        });
        if let Some(q) = input.get("question")
            && let Err(e) = self.start_side_turn(q)
        {
            self.controls.side.conversation = None;
            return Err(e);
        }
        self.controls
            .side
            .conversation
            .as_ref()
            .ok_or(("resource_gone", "Side conversation is no longer available.".into()))?
            .snapshot(None)
            .map_err(|(c, m)| (c, m.to_string()))
    }

    fn ctrl_btw_submit(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["conversationId"], &["question"]) {
            return Err(("invalid_input", "Unknown side conversation field.".into()));
        }
        let cid = input.get("conversationId").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or(("invalid_input", "Missing conversationId.".into()))?;
        if self.controls.side.conversation.as_ref().map(|c| c.id.as_str()) != Some(cid) {
            return Err(("resource_gone", "Side conversation is no longer available.".into()));
        }
        let q = input.get("question").ok_or(("invalid_input", "Side question must be nonempty and within its UTF-8 limit.".into()))?;
        self.start_side_turn(q)?;
        self.controls
            .side
            .conversation
            .as_ref()
            .ok_or(("resource_gone", "Side conversation is no longer available.".into()))?
            .snapshot(None)
            .map_err(|(c, m)| (c, m.to_string()))
    }

    fn ctrl_btw_cancel(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["conversationId"], &["turnId"]) {
            return Err(("invalid_input", "Unknown side conversation field.".into()));
        }
        let cid = input.get("conversationId").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or(("invalid_input", "Missing conversationId.".into()))?;
        let tid = input.get("turnId").and_then(Value::as_str);
        let Some(conv) = self.controls.side.conversation.as_mut().filter(|c| c.id == cid) else {
            return Err(("resource_gone", "Side conversation is no longer available.".into()));
        };
        if conv.active_turn_id.as_deref() != tid || tid.is_none() {
            return Err(("resource_gone", "The specified side turn is not running.".into()));
        }
        if let Some(cancel) = conv.active_cancel.take() {
            cancel.cancel();
        }
        if let Some(tid) = tid
            && let Some(turn) = conv.turns.iter_mut().find(|t| t.id == tid)
        {
            if turn.status != "unknown_effect" {
                turn.status = "cancelled";
            }
            turn.cleanup = "settled";
        }
        conv.active_turn_id = None;
        conv.revision += 1;
        conv.snapshot(None).map_err(|(c, m)| (c, m.to_string()))
    }

    fn ctrl_btw_close(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["conversationId"], &[]) {
            return Err(("invalid_input", "Unknown side conversation field.".into()));
        }
        let cid = input.get("conversationId").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or(("invalid_input", "Missing conversationId.".into()))?;
        if self.controls.side.conversation.as_ref().map(|c| c.id.as_str()) != Some(cid) {
            return Err(("resource_gone", "Side conversation is no longer available.".into()));
        }
        if let Some(conv) = self.controls.side.conversation.take()
            && let Some(cancel) = conv.active_cancel
        {
            cancel.cancel();
        }
        Ok(json!({"closed": true}))
    }

    fn query_btw_read(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["conversationId"], &["cursor"]) {
            return Err(("invalid_input", "Unknown side conversation field.".into()));
        }
        let cid = input.get("conversationId").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or(("invalid_input", "Missing conversationId.".into()))?;
        let Some(conv) = self.controls.side.conversation.as_ref().filter(|c| c.id == cid) else {
            return Err(("resource_gone", "Side conversation is no longer available.".into()));
        };
        conv.snapshot(input.get("cursor")).map_err(|(c, m)| (c, m.to_string()))
    }

    // ---- Operator Controls (`operator.execute / cancel / read`) ----

    fn ctrl_operator_execute(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        let (kind, source, exclude) = parse_operator_command(input).map_err(|(c, m)| (c, m.to_string()))?;
        if self.controls.operator.is_running() || self.meta.bash.is_running() {
            return Err(("busy", "An operator execution is still running in this session.".into()));
        }
        let op_id = uuid::Uuid::new_v4().to_string();
        let generation = self.controls.session_generation;
        self.controls.operator.generation = generation;
        let tx = self.meta.bash.tx.clone();
        let cwd = PathBuf::from(&self.session_cwd);
        let session_id = self.session_id.clone();

        let handle = if kind == "bash" {
            let job = crate::user_bash::spawn(&source, &cwd, Some(&session_id));
            let h = OperatorHandle::Bash(job.handle());
            let oid = op_id.clone();
            std::thread::spawn(move || {
                let mut collector = crate::user_bash::Collector::new();
                while let Ok(msg) = job.rx.recv() {
                    match msg {
                        crate::user_bash::BashMsg::Chunk(chunk) => {
                            collector.push(&chunk);
                            if let Some(tx) = &tx {
                                let _ = tx.send(Incoming::OperatorChunk { op_id: oid.clone(), text: chunk });
                            }
                        }
                        crate::user_bash::BashMsg::Done { exit_code, signal, cancelled, timed_out } => {
                            let res = collector.finish(exit_code, signal, cancelled, timed_out);
                            if let Some(tx) = &tx {
                                let _ = tx.send(Incoming::OperatorDone {
                                    op_id: oid,
                                    output: res.output,
                                    exit_code: res.exit_code,
                                    signal: res.signal,
                                    cancelled: res.cancelled,
                                    truncated: res.truncated,
                                    failed: false,
                                });
                            }
                            return;
                        }
                    }
                }
            });
            Some(h)
        } else {
            let cancel = Cancel::new();
            let h = OperatorHandle::Cancel(cancel.clone());
            let oid = op_id.clone();
            let src = source.clone();
            std::thread::spawn(move || {
                let output = Command::new("python3")
                    .args(["-c", &src])
                    .current_dir(&cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output();
                if let Some(tx) = &tx {
                    match output {
                        Ok(out) => {
                            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                            if !out.stderr.is_empty() {
                                combined.push_str(&String::from_utf8_lossy(&out.stderr));
                            }
                            if !combined.is_empty() {
                                let _ = tx.send(Incoming::OperatorChunk { op_id: oid.clone(), text: combined.clone() });
                            }
                            let _ = tx.send(Incoming::OperatorDone {
                                op_id: oid,
                                output: combined,
                                exit_code: out.status.code().map(i64::from),
                                signal: None,
                                cancelled: cancel.is_cancelled(),
                                truncated: false,
                                failed: false,
                            });
                        }
                        Err(_) => {
                            let _ = tx.send(Incoming::OperatorDone {
                                op_id: oid,
                                output: String::new(),
                                exit_code: None,
                                signal: None,
                                cancelled: cancel.is_cancelled(),
                                truncated: false,
                                failed: !cancel.is_cancelled(),
                            });
                        }
                    }
                }
            });
            Some(h)
        };

        while self.controls.operator.operations.len() >= OPERATOR_MAX_OPERATIONS {
            if let Some(oldest) = self.controls.operator.order.pop_front() {
                self.controls.operator.operations.remove(&oldest);
            } else {
                break;
            }
        }
        let exec = OperatorExec {
            operation_id: op_id.clone(),
            session_generation: generation,
            kind,
            exclude_from_context: exclude,
            status: "running",
            terminal: false,
            output: String::new(),
            output_truncated: false,
            exit_code: None,
            signal: None,
            error: None,
            deltas: VecDeque::new(),
            delta_chars: 0,
            cursor: 0,
            oldest_cursor: 0,
            deltas_truncated: false,
            cancel_requested: false,
            handle,
        };
        let snap = exec.snapshot_json(true);
        self.controls.operator.operations.insert(op_id.clone(), exec);
        self.controls.operator.order.push_back(op_id.clone());
        self.controls.operator.active_id = Some(op_id);
        Ok(json!({ "admission": "accepted", "operation": snap }))
    }

    fn ctrl_operator_cancel(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["operationId"], &[]) {
            return Err(("invalid_input", "Invalid operator input. Only the documented parameters are accepted.".into()));
        }
        let Some(oid) = input.get("operationId").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 128) else {
            return Err(("invalid_input", "Invalid operator input. Only the documented parameters are accepted.".into()));
        };
        let is_active = self.controls.operator.active_id.as_deref() == Some(oid);
        let Some(op) = self.controls.operator.operations.get_mut(oid) else {
            return Err(("not_found", "The operation does not belong to these controls, or has expired.".into()));
        };
        if op.terminal {
            return Err(("already_terminal", "The operator execution has already settled.".into()));
        }
        if !is_active {
            return Err(("not_found", "The operation does not belong to these controls, or has expired.".into()));
        }
        if op.status == "cancel_requested" {
            return Ok(op.snapshot_json(true));
        }
        op.cancel_requested = true;
        op.status = "cancel_requested";
        if let Some(handle) = &op.handle {
            handle.cancel();
        }
        Ok(op.snapshot_json(true))
    }

    fn query_operator_read(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["operationId"], &["cursor"]) {
            return Err(("invalid_input", "Invalid operator input. Only the documented parameters are accepted.".into()));
        }
        let Some(oid) = input.get("operationId").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 128) else {
            return Err(("invalid_input", "Invalid operator input. Only the documented parameters are accepted.".into()));
        };
        let Some(op) = self.controls.operator.operations.get(oid) else {
            return Err(("not_found", "The operation does not belong to these controls, or has expired.".into()));
        };
        let cursor = match input.get("cursor") {
            None => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n),
                None => return Err(("invalid_input", "Invalid operator input. Only the documented parameters are accepted.".into())),
            },
        };
        if let Some(c) = cursor {
            if c > op.cursor {
                return Err(("invalid_input", "Invalid operator input. Only the documented parameters are accepted.".into()));
            }
            if c < op.oldest_cursor {
                return Err(("stale_cursor", "The output cursor has expired; read without a cursor to obtain the retained snapshot.".into()));
            }
        }
        let is_active = self.controls.operator.active_id.as_deref() == Some(oid);
        let deltas: Vec<Value> = op
            .deltas
            .iter()
            .filter(|(c, _)| cursor.is_none_or(|cur| *c > cur))
            .map(|(c, t)| json!({"cursor": c, "text": t}))
            .collect();
        Ok(json!({
            "operation": op.snapshot_json(is_active),
            "deltas": deltas,
            "nextCursor": op.cursor,
            "deltasTruncated": op.deltas_truncated,
        }))
    }

    // ---- Activity & MCP Controls (`activity.*`, `mcp.*`) ----

    fn query_activity_snapshot(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "SDK activity control: invalid_input".into()));
        }
        let secrets = collect_stored_secrets(self.meta.paths.as_ref());
        let hub_snap = self.flow.hub.snapshot();
        let mut all_jobs = Vec::new();
        for key in ["running", "recent"] {
            if let Some(arr) = hub_snap.get(key).and_then(Value::as_array) {
                for row in arr {
                    all_jobs.push(row.clone());
                }
            }
        }
        let mut retained = HashSet::new();
        let mut jobs = Vec::new();
        let mut failed_ids = Vec::new();
        for row in all_jobs.iter().take(ACTIVITY_MAX_ENTRIES) {
            let job_id = row.get("jobId").and_then(Value::as_str).unwrap_or("").to_string();
            let generation = format!("job:{}", job_id.trim_start_matches("bg_"));
            let target = ActivityTarget { kind: "job", id: job_id.clone(), generation };
            let r = self
                .controls
                .activity
                .references
                .iter()
                .find(|(_, t)| *t == &target)
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| {
                    let k = uuid::Uuid::new_v4().to_string();
                    self.controls.activity.references.insert(k.clone(), target);
                    k
                });
            retained.insert(r.clone());
            let label = redact_activity_field(row.get("label").and_then(Value::as_str).unwrap_or(&job_id), &secrets);
            let status = row.get("status").and_then(Value::as_str).unwrap_or("running");
            if status == "failed" {
                failed_ids.push(job_id);
            }
            jobs.push(json!({
                "ref": r,
                "kind": "job",
                "label": label,
                "status": status,
                "controls": [],
                "readable": false,
                "jobKind": "bash",
                "backgrounded": true,
            }));
        }
        self.controls.activity.references.retain(|k, _| retained.contains(k));
        let failure_rev = format!("fail:{}", failed_ids.join(","));
        let failed_unacked = !failed_ids.is_empty()
            && self.controls.activity.acknowledged_revision.as_deref() != Some(failure_rev.as_str());
        let snap_ref = uuid::Uuid::new_v4().to_string();
        self.controls.activity.snapshot_ack = Some((snap_ref.clone(), failure_rev));
        let worst_state = if failed_unacked {
            "failed"
        } else if hub_snap.get("running").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            "running"
        } else {
            "idle"
        };
        Ok(json!({
            "ref": snap_ref,
            "jobs": jobs,
            "tasks": [],
            "crons": [],
            "truncated": {
                "jobs": all_jobs.len() > jobs.len(),
                "tasks": false,
                "crons": false,
            },
            "activeMonitorCount": 0,
            "activeCronCount": 0,
            "worstState": worst_state,
            "failedUnacknowledged": failed_unacked,
        }))
    }

    fn query_activity_detail(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        let (r, _) = validate_ref_input(input, false).map_err(|(c, m)| (c, m.to_string()))?;
        let Some(target) = self.controls.activity.references.get(&r) else {
            return Err(("not_found", "SDK activity control: not_found".into()));
        };
        let secrets = collect_stored_secrets(self.meta.paths.as_ref());
        Ok(json!({
            "entry": {
                "ref": r,
                "kind": target.kind,
                "label": redact_activity_field(&target.id, &secrets),
                "status": "running",
                "controls": [],
                "readable": false,
            }
        }))
    }

    fn ctrl_activity_operate(&self, input: &Map<String, Value>, action: &str) -> Result<Value, (&'static str, String)> {
        let (r, _) = validate_ref_input(input, action == "resume").map_err(|(c, m)| (c, m.to_string()))?;
        let Some(_target) = self.controls.activity.references.get(&r) else {
            return Err(("not_found", "SDK activity control: not_found".into()));
        };
        Err(("read_only", "SDK activity control: read_only".into()))
    }

    fn ctrl_activity_acknowledge(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        let (r, _) = validate_ref_input(input, false).map_err(|(c, m)| (c, m.to_string()))?;
        let Some((expected_ref, rev)) = self.controls.activity.snapshot_ack.clone() else {
            return Err(("not_found", "SDK activity control: not_found".into()));
        };
        if r != expected_ref {
            return Err(("not_found", "SDK activity control: not_found".into()));
        }
        // 단일 사용 소비(#7979)
        self.controls.activity.snapshot_ack = None;
        self.controls.activity.acknowledged_revision = Some(rev);
        Ok(json!({"acknowledged": true}))
    }

    fn query_mcp_snapshot(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "SDK activity control: invalid_input".into()));
        }
        self.controls.activity.mcp_references.clear();
        Ok(json!({
            "scope": "factory_manager_may_be_shared",
            "servers": [],
            "truncated": false,
        }))
    }

    fn ctrl_mcp_operate(&self, input: &Map<String, Value>, _action: &str) -> Result<Value, (&'static str, String)> {
        let (r, _) = validate_ref_input(input, false).map_err(|(c, m)| (c, m.to_string()))?;
        if !self.controls.activity.mcp_references.contains_key(&r) {
            return Err(("not_found", "SDK activity control: not_found".into()));
        }
        Err(("unavailable", "SDK activity control: unavailable".into()))
    }

    // ---- Scoped Preferences (`model.roles.get`, `model.role.set`, `model.select`, `model.profile.select`, `config.write`) ----

    fn build_role_models(&self) -> Value {
        let roles: Vec<Value> = AGENT_ROLES
            .iter()
            .map(|&role| {
                let session_sel = self.controls.role_overrides.get(role).cloned();
                let owned = session_sel.is_some();
                let effective = session_sel
                    .as_deref()
                    .and_then(|s| s.split_once('/'))
                    .and_then(|(p, id)| self.registry.find(p, id))
                    .or_else(|| self.current_model())
                    .map(|m| {
                        json!({
                            "provider": m.provider,
                            "modelId": m.id,
                            "name": m.name,
                            "thinkingLevel": self.meta.thinking,
                        })
                    });
                json!({
                    "role": role,
                    "configured": session_sel,
                    "effective": effective,
                    "source": if owned { "session" } else { "default" },
                    "configurationResolution": {
                        "effectiveLayer": if owned { "runtime" } else { "default" },
                        "allowedLayers": ["global", "project", "runtime"],
                    },
                    "canClear": owned,
                })
            })
            .collect();
        json!({"roles": roles})
    }

    fn query_model_roles(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        validate_preference_value(&Value::Object(input.clone()), 0).map_err(|(c, m)| (c, m.to_string()))?;
        if !input.is_empty() {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        }
        Ok(self.build_role_models())
    }

    fn ctrl_model_role_set(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        validate_preference_value(&Value::Object(input.clone()), 0).map_err(|(c, m)| (c, m.to_string()))?;
        if !exact_keys(input, &["role", "modelId"], &[]) {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        }
        let Some(role) = input.get("role").and_then(Value::as_str).filter(|r| AGENT_ROLES.contains(r)) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        match input.get("modelId") {
            Some(Value::Null) => {
                self.controls.role_overrides.remove(role);
            }
            Some(Value::String(qualified)) if !qualified.is_empty() && qualified.len() <= 4096 => {
                let Some((provider, model_id)) = qualified.split_once('/') else {
                    return Err(("invalid_input", "Invalid preference control input.".into()));
                };
                if provider.is_empty() || model_id.is_empty() || self.registry.find(provider, model_id).is_none() {
                    return Err(("invalid_input", "Invalid preference control input.".into()));
                }
                self.controls.role_overrides.insert(role.to_string(), qualified.clone());
            }
            _ => return Err(("invalid_input", "Invalid preference control input.".into())),
        }
        let mut out = object(self.build_role_models());
        out.insert("role".into(), json!(role));
        out.insert("scope".into(), json!("session"));
        out.insert("durability".into(), json!("session"));
        out.insert("applied".into(), json!(true));
        out.insert("application".into(), json!("session"));
        Ok(Value::Object(out))
    }

    fn ctrl_model_select(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        validate_preference_value(&Value::Object(input.clone()), 0).map_err(|(c, m)| (c, m.to_string()))?;
        if !exact_keys(input, &["provider", "modelId", "scope"], &[]) {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        }
        let Some(provider) = input.get("provider").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 4096) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        let Some(model_id) = input.get("modelId").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 4096) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        let Some(scope) = input.get("scope").and_then(Value::as_str).filter(|s| matches!(*s, "session" | "global")) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        let Some(model) = self.registry.find(provider, model_id).cloned() else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        if scope == "global" {
            let Some(paths) = self.meta.paths.as_ref() else {
                return Err(("persistence_unavailable", "Durable preference storage is unavailable.".into()));
            };
            let selector = format!("{provider}/{model_id}");
            gjc_session::settings_write::set_global(paths, "modelRoles.default", json!(selector))
                .map_err(|_| ("preference_failed", "The preference operation could not be completed.".into()))?;
        }
        self.meta.model = Some((model.provider.clone(), model.id.clone()));
        self.runtime_ops.push(RuntimeOp::SetModel(Box::new(model)));
        Ok(json!({
            "provider": provider,
            "modelId": model_id,
            "scope": scope,
            "durability": if scope == "global" { "persisted" } else { "session" },
            "applied": true,
            "application": "session",
        }))
    }

    fn ctrl_model_profile_select(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        validate_preference_value(&Value::Object(input.clone()), 0).map_err(|(c, m)| (c, m.to_string()))?;
        if !exact_keys(input, &["name", "scope"], &[]) {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        }
        let Some(name) = input.get("name").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 4096) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        let Some(scope) = input.get("scope").and_then(Value::as_str).filter(|s| matches!(*s, "session" | "global")) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        if scope == "global" && self.meta.paths.is_none() {
            return Err(("persistence_unavailable", "Durable preference storage is unavailable.".into()));
        }
        let ready = match crate::host_profiles::pick(&self.registry, name, &|m, level| meta::resolve_thinking(Some(m), level)) {
            crate::host_profiles::Pick::Ready(r) => *r,
            crate::host_profiles::Pick::Unknown(_) => return Err(("invalid_input", "Invalid preference control input.".into())),
            crate::host_profiles::Pick::Unusable => return Err(("preference_failed", "The preference operation could not be completed.".into())),
        };
        if scope == "global"
            && let Some(paths) = self.meta.paths.as_ref()
        {
            gjc_session::settings_write::set_global(paths, "modelProfile.default", json!(ready.id))
                .map_err(|_| ("preference_failed", "The preference operation could not be completed.".into()))?;
        }
        let wanted_level = ready
            .level
            .clone()
            .or_else(|| ready.model.thinking.as_ref().and_then(|t| t.default_level.clone()))
            .or_else(|| self.meta.thinking.clone());
        let resolved = wanted_level.as_deref().and_then(|l| meta::resolve_thinking(Some(&ready.model), l));
        self.meta.model = Some((ready.model.provider.clone(), ready.model.id.clone()));
        self.meta.thinking = resolved.clone();
        let profile_id = ready.id.clone();
        self.controls.active_profile = Some(profile_id.clone());
        self.runtime_ops
            .push(RuntimeOp::SetProfile(Box::new(ready.model), ready.chain, ready.id, resolved, ready.roles));
        Ok(json!({
            "profileId": profile_id,
            "scope": scope,
            "durability": if scope == "global" { "persisted" } else { "session" },
            "applied": true,
            "application": "session",
        }))
    }

    fn ctrl_config_write(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        validate_preference_value(&Value::Object(input.clone()), 0).map_err(|(c, m)| (c, m.to_string()))?;
        if !exact_keys(input, &["scope", "patch"], &[]) {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        }
        let Some(scope) = input.get("scope").and_then(Value::as_str).filter(|s| matches!(*s, "session" | "global" | "project")) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        let Some(patch) = input.get("patch").and_then(Value::as_object).filter(|p| !p.is_empty()) else {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        };
        if contains_secret_config_key(&Value::Object(patch.clone())) {
            return Err(("secret_field_forbidden", "Secret fields are not accepted by preference controls.".into()));
        }
        for key in patch.keys() {
            if key == "modelRoles"
                || key == "task.agentModelOverrides"
                || key.starts_with("modelProfile.")
                || key.starts_with("notifications.")
                || key == "session.ownership"
                || key.starts_with("session.ownership.")
            {
                return Err(("invalid_input", "Invalid preference control input.".into()));
            }
        }
        if !config::patch_issues(patch).is_empty() {
            return Err(("invalid_input", "Invalid preference control input.".into()));
        }
        let keys: Vec<String> = patch.keys().cloned().collect();
        match scope {
            "session" => {
                for (k, v) in patch {
                    self.controls.session_config_overrides.insert(k.clone(), v.clone());
                    self.meta.overrides.insert(k.clone(), v.clone());
                }
                self.meta.config_revision += 1;
                Ok(json!({
                    "scope": "session",
                    "durability": "session",
                    "applied": true,
                    "application": "settings",
                    "paths": keys,
                    "settings": [],
                }))
            }
            "global" => {
                let Some(paths) = self.meta.paths.clone() else {
                    return Err(("persistence_unavailable", "Durable preference storage is unavailable.".into()));
                };
                for (k, v) in patch {
                    gjc_session::settings_write::set_global(&paths, k, v.clone())
                        .map_err(|_| ("preference_failed", "The preference operation could not be completed.".into()))?;
                    self.meta.overrides.insert(k.clone(), v.clone());
                }
                self.meta.config_revision += 1;
                Ok(json!({
                    "scope": "global",
                    "durability": "persisted",
                    "applied": true,
                    "application": "settings",
                    "paths": keys,
                    "settings": [],
                }))
            }
            "project" => {
                let Some(paths) = self.meta.paths.clone() else {
                    return Err(("persistence_unavailable", "Durable preference storage is unavailable.".into()));
                };
                let project_file = validate_project_config_path(Path::new(&self.session_cwd), &paths.config_yml())
                    .map_err(|(c, m)| (c, m.to_string()))?;
                write_yaml_config_patch(&project_file, patch)
                    .map_err(|_| ("preference_failed", "The preference operation could not be completed.".into()))?;
                Ok(json!({
                    "scope": "project",
                    "durability": "persisted",
                    "applied": false,
                    "application": "next-session",
                    "paths": keys,
                    "settings": [],
                }))
            }
            _ => Err(("invalid_input", "Invalid preference control input.".into())),
        }
    }

    // ---- Secure-Local Authorization Controls (`auth.*`) ----

    fn all_auth_provider_ids(&self) -> Vec<String> {
        let mut ids: HashSet<String> = list_provider_auth_descriptors().into_iter().map(|d| d.id).collect();
        for m in self.registry.host_listing() {
            ids.insert(m.provider);
        }
        let mut sorted: Vec<String> = ids.into_iter().collect();
        sorted.sort();
        sorted
    }

    fn auth_provider_status(&self, provider: &str) -> Value {
        let desc = get_provider_auth_descriptor(provider);
        let mut kinds: Vec<&str> = Vec::new();
        if let Some(paths) = self.meta.paths.as_ref() {
            let db = AuthDb::new(&paths.agent_db());
            if let Ok(rows) = db.list_active(provider) {
                for row in rows {
                    if row.kind == "api_key" && !kinds.contains(&"api_key") {
                        kinds.push("api_key");
                    } else if row.kind == "oauth" && !kinds.contains(&"oauth") {
                        kinds.push("oauth");
                    }
                }
            }
        }
        kinds.sort_unstable();
        let stored = !kinds.is_empty();
        let env_present = list_env_api_key_names(provider).iter().any(|k| env_var_non_empty(k).is_some());
        let configured = stored || env_present || self.registry.provider_authenticated(provider);
        let can_enroll = desc.methods.sign_in.is_some() && provider != "opencodex";
        let can_store_api_key = desc.methods.api_key.is_some() && provider != "opencodex";
        let mut obj = object(json!({
            "provider": provider,
            "displayName": sanitize_single_line(&desc.display_name, 120),
            "category": desc.category,
            "methods": desc.methods,
            "canEnroll": can_enroll,
            "canStoreApiKey": can_store_api_key,
            "stored": stored,
            "configured": configured,
            "credentialKinds": kinds,
        }));
        if desc.desktop_hidden == Some(true) {
            obj.insert("desktopHidden".into(), json!(true));
        }
        if let Some(flow) = self.controls.auth_setup.flows.values().find(|f| f.provider == provider) {
            obj.insert(
                "flow".into(),
                json!({
                    "flowId": flow.id,
                    "status": flow.status,
                    "providerSettled": matches!(flow.status, "stored" | "cancelled" | "error"),
                }),
            );
        }
        Value::Object(obj)
    }

    fn require_auth_provider(&self, input: &Map<String, Value>) -> Result<String, (&'static str, String)> {
        let Some(p) = input.get("provider").and_then(Value::as_str) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        if p.is_empty() || p.len() > 128 || has_control_chars(p) || !valid_provider_id_syntax(p) {
            return Err(("invalid_input", "Unknown authorization provider".into()));
        }
        if !self.all_auth_provider_ids().iter().any(|id| id == p) {
            return Err(("invalid_input", "Unknown authorization provider".into()));
        }
        Ok(p.to_string())
    }

    fn query_auth_providers_status(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let rows: Vec<Value> = self.all_auth_provider_ids().iter().map(|p| self.auth_provider_status(p)).collect();
        Ok(Value::Array(rows))
    }

    fn query_auth_status(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["provider"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let provider = self.require_auth_provider(input)?;
        Ok(self.auth_provider_status(&provider))
    }

    fn query_auth_read(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["flowId"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let Some(fid) = input.get("flowId").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 128) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        let Some(flow) = self.controls.auth_setup.flows.get(fid) else {
            return Err(("resource_gone", "Authorization flow was not found.".into()));
        };
        let stored = self.auth_provider_status(&flow.provider).get("stored").and_then(Value::as_bool).unwrap_or(false);
        let mut obj = object(json!({
            "id": flow.id,
            "provider": flow.provider,
            "status": flow.status,
            "stored": stored,
        }));
        if let Some(err) = flow.error {
            obj.insert("error".into(), json!(err));
        }
        if let Some(code) = flow.error_code {
            obj.insert("errorCode".into(), json!(code));
        }
        Ok(Value::Object(obj))
    }

    fn query_auth_accounts_list(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &[], &["provider"]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let provider_filter = if input.contains_key("provider") {
            Some(self.require_auth_provider(input)?)
        } else {
            None
        };
        let Some(paths) = self.meta.paths.as_ref() else {
            return Ok(json!([]));
        };
        let db = AuthDb::new(&paths.agent_db());
        let providers: Vec<String> = match provider_filter {
            Some(p) => vec![p],
            None => self.all_auth_provider_ids(),
        };
        let mut accounts = Vec::new();
        for provider in providers {
            let Ok(rows) = db.list_all(&provider) else { continue };
            for row in rows {
                let email = row.data.get("email").and_then(Value::as_str).map(str::to_string);
                let label = email
                    .clone()
                    .or_else(|| row.data.get("accountId").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| format!("{} #{}", row.kind, row.id));
                let mut item = object(json!({
                    "provider": row.provider,
                    "accountId": row.id.to_string(),
                    "credentialKind": row.kind,
                    "label": sanitize_single_line(&label, 120),
                    "disabled": row.disabled_cause.is_some(),
                    "revision": row.revision,
                }));
                if let Some(e) = email {
                    item.insert("email".into(), json!(sanitize_single_line(&e, 120)));
                }
                accounts.push(Value::Object(item));
            }
        }
        Ok(Value::Array(accounts))
    }

    fn ctrl_auth_start(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["provider"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let provider = self.require_auth_provider(input)?;
        if self.controls.auth_setup.active_flow_id.is_some() {
            return Err(("busy", "Authorization is busy".into()));
        }
        let status = self.auth_provider_status(&provider);
        if status.get("canEnroll").and_then(Value::as_bool) != Some(true) {
            return Err(("invalid_input", "Provider sign-in is unavailable.".into()));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let rec = AuthFlowRecord {
            id: id.clone(),
            provider: provider.clone(),
            status: "waiting",
            error: None,
            error_code: None,
        };
        self.controls.auth_setup.flows.insert(id.clone(), rec);
        self.controls.auth_setup.active_flow_id = Some(id.clone());
        Ok(json!({
            "id": id,
            "provider": provider,
            "status": "waiting",
            "stored": status.get("stored").and_then(Value::as_bool).unwrap_or(false),
        }))
    }

    fn ctrl_auth_answer(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["flowId", "promptId", "answer"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let Some(fid) = input.get("flowId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        let Some(_pid) = input.get("promptId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        let Some(ans) = input.get("answer").and_then(Value::as_str) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        if ans.len() > 32_000 || has_control_chars(ans) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        if !self.controls.auth_setup.flows.contains_key(fid) {
            return Err(("resource_gone", "Authorization flow was not found.".into()));
        }
        self.query_auth_read(&object(json!({"flowId": fid})))
    }

    fn ctrl_auth_cancel(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["flowId"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let Some(fid) = input.get("flowId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        let Some(flow) = self.controls.auth_setup.flows.get_mut(fid) else {
            return Err(("resource_gone", "Authorization flow was not found.".into()));
        };
        flow.status = "cancelled";
        flow.error = Some("Authorization was cancelled");
        flow.error_code = Some("cancelled");
        if self.controls.auth_setup.active_flow_id.as_deref() == Some(fid) {
            self.controls.auth_setup.active_flow_id = None;
        }
        self.query_auth_read(&object(json!({"flowId": fid})))
    }

    fn ctrl_auth_api_key_store(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["provider", "apiKey"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let provider = self.require_auth_provider(input)?;
        let Some(key) = input.get("apiKey").and_then(Value::as_str) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        if key.is_empty() || key.len() > 32_000 || key.trim() != key || key.starts_with('!') || has_control_chars(key) {
            return Err(("invalid_input", "API key storage is unavailable".into()));
        }
        if self.controls.auth_setup.active_flow_id.is_some() {
            return Err(("busy", "Authorization is busy".into()));
        }
        let status = self.auth_provider_status(&provider);
        if status.get("canStoreApiKey").and_then(Value::as_bool) != Some(true) {
            return Err(("invalid_input", "API key storage is unavailable".into()));
        }
        if !is_header_compatible_api_key(key) {
            return Err(("invalid_key", "The provider rejected the API key".into()));
        }
        let Some(paths) = self.meta.paths.as_ref() else {
            return Err(("unavailable", "API key storage is unavailable".into()));
        };
        let db = AuthDb::new(&paths.agent_db());
        db.ensure_schema().map_err(|_| ("internal", "API key was not stored".into()))?;
        // Replace existing rows (`methods.apiKey.replacesSignIn`) then insert api_key.
        let _ = db.hard_remove_provider(&provider);
        let data = json!({"type": "api_key", "key": key}).to_string();
        db.upsert(&provider, "api_key", &data, None)
            .map_err(|_| ("internal", "API key was not stored".into()))?;
        Ok(json!({
            "provider": provider,
            "saved": true,
            "catalogRefreshed": true,
        }))
    }

    fn ctrl_auth_accounts_remove(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["provider", "accountId"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let provider = self.require_auth_provider(input)?;
        let Some(account_id) = input.get("accountId").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 128) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        let Ok(row_id) = account_id.parse::<i64>() else {
            return Err(("resource_gone", "Account was not found.".into()));
        };
        let Some(paths) = self.meta.paths.as_ref() else {
            return Err(("unavailable", "Credential storage is unavailable.".into()));
        };
        let db = AuthDb::new(&paths.agent_db());
        let rows = db.list_all(&provider).map_err(|_| ("internal", "Could not read accounts.".into()))?;
        let Some(target) = rows.iter().find(|r| r.id == row_id) else {
            return Err(("resource_gone", "Account was not found.".into()));
        };
        match db.remove_hard(&provider, &[(target.id, target.revision)]) {
            Ok(Some(_)) => Ok(json!({
                "provider": provider,
                "accountId": account_id,
                "removed": true,
                "catalogRefreshed": true,
            })),
            Ok(None) => Err(("busy", "Account changed while removing; retry.".into())),
            Err(_) => Err(("internal", "Account could not be removed.".into())),
        }
    }

    fn ctrl_auth_import_discover(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        self.controls.auth_setup.imports.clear();
        let Some(paths) = self.meta.paths.as_ref() else {
            return Ok(json!([]));
        };
        let home = paths.home();
        let mut out = Vec::new();
        // Codex ~/.codex/auth.json
        let codex_auth = home.join(".codex").join("auth.json");
        if let Ok(text) = fs::read_to_string(&codex_auth)
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
            && let Some(key) = obj.get("OPENAI_API_KEY").and_then(Value::as_str).filter(|k| !k.trim().is_empty() && !k.starts_with('!'))
        {
            let cid = uuid::Uuid::new_v4().to_string();
            self.controls.auth_setup.imports.insert(
                cid.clone(),
                ImportCandidate {
                    id: cid.clone(),
                    source: "codex".into(),
                    provider: "openai".into(),
                    credential_type: "api_key",
                    label: "Codex OpenAI API key".into(),
                    data: json!({"type": "api_key", "key": key.trim()}),
                },
            );
            out.push(json!({
                "id": cid,
                "source": "codex",
                "provider": "openai",
                "credentialKind": "api_key",
                "label": "Codex OpenAI API key",
            }));
        }
        Ok(Value::Array(out))
    }

    fn ctrl_auth_import_apply(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["ids"], &[]) {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let Some(arr) = input.get("ids").and_then(Value::as_array) else {
            return Err(("invalid_input", "Invalid authorization input".into()));
        };
        if arr.is_empty() || arr.len() > 16 {
            return Err(("invalid_input", "Invalid authorization input".into()));
        }
        let mut seen = HashSet::new();
        let mut selected = Vec::new();
        for item in arr {
            let Some(cid) = item.as_str() else {
                return Err(("invalid_input", "Invalid authorization input".into()));
            };
            if !seen.insert(cid) {
                return Err(("invalid_input", "Invalid authorization input".into()));
            }
            let Some(cand) = self.controls.auth_setup.imports.get(cid).cloned() else {
                return Err(("invalid_input", "Invalid authorization input".into()));
            };
            selected.push(cand);
        }
        let Some(paths) = self.meta.paths.as_ref() else {
            return Err(("unavailable", "Credential storage is unavailable.".into()));
        };
        let db = AuthDb::new(&paths.agent_db());
        db.ensure_schema().map_err(|_| ("internal", "Could not initialize credential store.".into()))?;
        let mut results = Vec::new();
        let mut imported_any = false;
        for cand in selected {
            self.controls.auth_setup.imports.remove(&cand.id);
            match db.upsert(&cand.provider, cand.credential_type, &cand.data.to_string(), None) {
                Ok(_) => {
                    imported_any = true;
                    results.push(json!({
                        "id": cand.id,
                        "source": cand.source,
                        "provider": cand.provider,
                        "label": cand.label,
                        "outcome": "imported",
                    }));
                }
                Err(_) => {
                    results.push(json!({
                        "id": cand.id,
                        "source": cand.source,
                        "provider": cand.provider,
                        "label": cand.label,
                        "outcome": "failed",
                    }));
                }
            }
        }
        Ok(json!({
            "results": results,
            "catalogRefreshed": imported_any,
        }))
    }

    // ---- Secure-Local Provider Setup Controls (`provider.*`) ----

    fn has_stored_key_for(&self, provider: &str) -> bool {
        let Some(paths) = self.meta.paths.as_ref() else { return false };
        let db = AuthDb::new(&paths.agent_db());
        db.list_active(provider)
            .map(|rows| rows.iter().any(|r| r.kind == "api_key"))
            .unwrap_or(false)
    }

    fn has_signed_in_accounts(&self, provider: &str) -> bool {
        let Some(paths) = self.meta.paths.as_ref() else { return false };
        let db = AuthDb::new(&paths.agent_db());
        db.list_active(provider)
            .map(|rows| rows.iter().any(|r| r.kind == "oauth"))
            .unwrap_or(false)
    }

    fn query_provider_presets_list(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !input.is_empty() {
            return Err(("invalid_input", "The request has an unknown field.".into()));
        }
        let configured_providers: HashSet<String> = self
            .meta
            .paths
            .as_ref()
            .and_then(|p| read_models_yml_root(&p.models_yml()).ok())
            .and_then(|root| root.get("providers").and_then(Value::as_object).cloned())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let summaries: Vec<Value> = provider_presets()
            .iter()
            .map(|preset| {
                let key_stored = self.has_stored_key_for(&preset.provider_id);
                let env_set = env_var_non_empty(&preset.api_key_env).is_some();
                let requires_base_url = preset.parameterized || preset.base_url.is_none();
                json!({
                    "id": preset.id,
                    "name": preset.name,
                    "description": preset.description,
                    "compatibility": preset.compatibility,
                    "baseUrl": preset.base_url,
                    "requiresBaseUrl": requires_base_url,
                    "needsKey": !key_stored && !env_set,
                    "keyStored": key_stored,
                    "provider": preset.provider_id,
                    "configured": configured_providers.contains(&preset.provider_id),
                })
            })
            .collect();
        Ok(Value::Array(summaries))
    }

    fn query_provider_endpoint_get(&self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["provider"], &[]) {
            return Err(("invalid_input", "The request has an unknown field.".into()));
        }
        let Some(provider) = input.get("provider").and_then(Value::as_str).filter(|p| ENDPOINT_PROVIDERS.contains(p)) else {
            return Err(("invalid_input", "Unknown endpoint provider.".into()));
        };
        let desc = get_provider_auth_descriptor(provider);
        let fields = desc.methods.endpoint.map(|e| e.fields).unwrap_or_default();
        let (env_url, default_url, _rule, env_first, keyless_mode) = endpoint_env_and_default(provider);
        let entry = self
            .meta
            .paths
            .as_ref()
            .and_then(|p| read_models_yml_root(&p.models_yml()).ok())
            .and_then(|root| root.get("providers")?.as_object()?.get(provider)?.as_object().cloned());
        let saved_url = entry.as_ref().and_then(|e| e.get("baseUrl")).and_then(Value::as_str).map(str::to_string);
        let (chosen_url, src_label) = if env_first {
            if let Some(u) = env_url.as_deref() {
                (Some(u), "env")
            } else if let Some(u) = saved_url.as_deref() {
                (Some(u), "models.yml")
            } else {
                (default_url, "default")
            }
        } else if let Some(u) = saved_url.as_deref() {
            (Some(u), "models.yml")
        } else if let Some(u) = env_url.as_deref() {
            (Some(u), "env")
        } else {
            (default_url, "default")
        };
        let mut values = Map::new();
        let mut source = Map::new();
        if let Some(raw_url) = chosen_url
            && let Some(safe) = display_url_safe(raw_url)
        {
            values = decompose_endpoint_values(provider, &safe);
            for key in values.keys() {
                source.insert(key.clone(), json!(src_label));
            }
        }
        let mut out = object(json!({
            "provider": provider,
            "fields": fields,
            "values": values,
            "source": source,
        }));
        if keyless_mode.is_some() && entry.as_ref().and_then(|e| e.get("auth")).and_then(Value::as_str) == Some("none") {
            out.insert("keyless".into(), json!(true));
        }
        Ok(Value::Object(out))
    }

    fn ctrl_provider_preset_add(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["presetId"], &["apiKey", "baseUrl", "replace", "keepStoredKey"]) {
            return Err(("invalid_input", "The request has an unknown field.".into()));
        }
        let Some(preset_id) = input.get("presetId").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 128 && !has_control_chars(s)) else {
            return Err(("invalid_input", "Choose a valid provider preset.".into()));
        };
        let Some(preset) = find_provider_preset(preset_id) else {
            return Err(("invalid_input", "Choose a valid provider preset.".into()));
        };
        let replace = match input.get("replace") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(("invalid_input", "The request has a malformed flag.".into())),
        };
        let keep_stored_key = match input.get("keepStoredKey") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(("invalid_input", "The request has a malformed flag.".into())),
        };
        let api_key = match input.get("apiKey") {
            None => None,
            Some(Value::String(k)) if !k.is_empty() && k.len() <= 32_000 && k.trim() == k && !k.starts_with('!') && !has_control_chars(k) => {
                Some(k.clone())
            }
            Some(_) => return Err(("invalid_input", "The API key is malformed.".into())),
        };
        let base_url = match (input.get("baseUrl"), preset.base_url.as_deref()) {
            (Some(Value::String(raw)), _) => validate_endpoint_url(raw.trim(), "https-or-loopback").map_err(|(c, m)| (c, m.to_string()))?,
            (Some(_), _) => return Err(("invalid_input", "Enter a full address, such as https://example.com/v1.".into())),
            (None, Some(fixed)) => fixed.to_string(),
            (None, None) => return Err(("invalid_input", "Enter a full address, such as https://example.com/v1.".into())),
        };
        let Some(paths) = self.meta.paths.clone() else {
            return Err(("unavailable", "Provider setup needs a models.yml configuration file.".into()));
        };
        let mut root = read_models_yml_root(&paths.models_yml()).map_err(|(c, m)| (c, m.to_string()))?;
        let providers = root
            .entry("providers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(providers_map) = providers.as_object_mut() else {
            return Err(("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()));
        };
        if providers_map.contains_key(&preset.provider_id) && !replace {
            return Err(("already_exists", "This provider is already configured; pass replace: true to overwrite it.".into()));
        }
        if api_key.is_some() && self.has_signed_in_accounts(&preset.provider_id) {
            return Err(("signed_in_accounts", "Sign out existing accounts before replacing this provider with an API key.".into()));
        }
        let key_stored = self.has_stored_key_for(&preset.provider_id);
        let env_set = env_var_non_empty(&preset.api_key_env).is_some();
        if api_key.is_none() && !key_stored && !env_set {
            return Err(("credential_required", "Enter an API key or set the provider environment variable.".into()));
        }
        if api_key.is_none()
            && key_stored
            && !keep_stored_key
            && let Some(prev_url) = providers_map.get(&preset.provider_id).and_then(|e| e.get("baseUrl")).and_then(Value::as_str)
            && endpoint_origin(prev_url) != endpoint_origin(&base_url)
        {
            return Err(("credential_rebind_required", "Changing the endpoint origin requires a new key or keepStoredKey: true.".into()));
        }
        let credential_src = if let Some(key) = api_key {
            let db = AuthDb::new(&paths.agent_db());
            db.ensure_schema().map_err(|_| ("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()))?;
            db.upsert(&preset.provider_id, "api_key", &json!({"type": "api_key", "key": key}).to_string(), None)
                .map_err(|_| ("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()))?;
            "stored"
        } else if key_stored {
            "stored"
        } else {
            "environment"
        };
        let mut entry = Map::new();
        entry.insert("baseUrl".into(), json!(base_url));
        entry.insert("api".into(), json!(preset.api));
        entry.insert("apiKeyEnv".into(), json!(preset.api_key_env));
        if !preset.models.is_empty() {
            entry.insert("models".into(), json!(preset.models.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()));
        }
        if let Some(disc) = &preset.discovery {
            entry.insert("discovery".into(), disc.clone());
        }
        if let Some(compat) = &preset.compat {
            entry.insert("compat".into(), compat.clone());
        }
        providers_map.insert(preset.provider_id.clone(), Value::Object(entry));
        write_models_yml_atomic(&paths.models_yml(), &root).map_err(|(c, m)| (c, m.to_string()))?;
        Ok(json!({
            "provider": preset.provider_id,
            "saved": true,
            "credential": credential_src,
            "catalogRefreshed": true,
        }))
    }

    fn ctrl_provider_custom_add(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(
            input,
            &["id", "compatibility", "baseUrl"],
            &["api", "apiKey", "models", "discover", "replace", "keepStoredKey"],
        ) {
            return Err(("invalid_input", "The request has an unknown field.".into()));
        }
        let Some(provider_id) = input.get("id").and_then(Value::as_str).filter(|s| valid_custom_provider_id(s)) else {
            return Err(("invalid_input", "The custom provider ID is malformed.".into()));
        };
        let Some(compat) = input.get("compatibility").and_then(Value::as_str).filter(|c| matches!(*c, "openai" | "anthropic")) else {
            return Err(("invalid_input", "Compatibility must be openai or anthropic.".into()));
        };
        let api = match input.get("api") {
            None => if compat == "anthropic" { "anthropic-messages" } else { "openai-completions" },
            Some(Value::String(a)) if matches!(a.as_str(), "openai-completions" | "openai-responses" | "anthropic-messages") => a.as_str(),
            Some(_) => return Err(("invalid_input", "Unsupported provider API.".into())),
        };
        let Some(raw_url) = input.get("baseUrl").and_then(Value::as_str) else {
            return Err(("invalid_input", "Enter a full address, such as https://example.com/v1.".into()));
        };
        let base_url = validate_endpoint_url(raw_url.trim(), "https-or-loopback").map_err(|(c, m)| (c, m.to_string()))?;
        let replace = match input.get("replace") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(("invalid_input", "The request has a malformed flag.".into())),
        };
        let api_key = match input.get("apiKey") {
            None => None,
            Some(Value::String(k)) if !k.is_empty() && k.len() <= 32_000 && k.trim() == k && !k.starts_with('!') && !has_control_chars(k) => {
                Some(k.clone())
            }
            Some(_) => return Err(("invalid_input", "The API key is malformed.".into())),
        };
        let models: Vec<Value> = match input.get("models") {
            None => Vec::new(),
            Some(Value::Array(arr)) => {
                let mut out = Vec::new();
                for item in arr {
                    let Some(mid) = item.as_str().filter(|s| !s.trim().is_empty() && s.len() <= 256 && !has_control_chars(s)) else {
                        return Err(("invalid_input", "Model list entries must be non-empty strings.".into()));
                    };
                    out.push(json!({"id": mid.trim()}));
                }
                out
            }
            Some(_) => return Err(("invalid_input", "Model list must be an array of strings.".into())),
        };
        let Some(paths) = self.meta.paths.clone() else {
            return Err(("unavailable", "Provider setup needs a models.yml configuration file.".into()));
        };
        let mut root = read_models_yml_root(&paths.models_yml()).map_err(|(c, m)| (c, m.to_string()))?;
        let providers = root
            .entry("providers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(providers_map) = providers.as_object_mut() else {
            return Err(("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()));
        };
        if providers_map.contains_key(provider_id) && !replace {
            return Err(("already_exists", "This provider is already configured; pass replace: true to overwrite it.".into()));
        }
        let mut entry = Map::new();
        entry.insert("baseUrl".into(), json!(base_url));
        entry.insert("api".into(), json!(api));
        if !models.is_empty() {
            entry.insert("models".into(), Value::Array(models));
        }
        let cred_src = if let Some(key) = api_key {
            let db = AuthDb::new(&paths.agent_db());
            db.ensure_schema().map_err(|_| ("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()))?;
            db.upsert(provider_id, "api_key", &json!({"type": "api_key", "key": key}).to_string(), None)
                .map_err(|_| ("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()))?;
            Some("stored")
        } else if self.has_stored_key_for(provider_id) {
            Some("stored")
        } else {
            entry.insert("auth".into(), json!("none"));
            None
        };
        providers_map.insert(provider_id.to_string(), Value::Object(entry));
        write_models_yml_atomic(&paths.models_yml(), &root).map_err(|(c, m)| (c, m.to_string()))?;
        let mut res = object(json!({
            "provider": provider_id,
            "saved": true,
            "catalogRefreshed": true,
        }));
        if let Some(c) = cred_src {
            res.insert("credential".into(), json!(c));
        }
        Ok(Value::Object(res))
    }

    fn ctrl_provider_endpoint_set(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        if !exact_keys(input, &["provider", "values"], &["keepStoredKey"]) {
            return Err(("invalid_input", "The request has an unknown field.".into()));
        }
        let Some(provider) = input.get("provider").and_then(Value::as_str).filter(|p| ENDPOINT_PROVIDERS.contains(p)) else {
            return Err(("invalid_input", "Unknown endpoint provider.".into()));
        };
        let Some(values) = input.get("values").and_then(Value::as_object) else {
            return Err(("invalid_input", "The endpoint values are malformed.".into()));
        };
        let keep_stored_key = match input.get("keepStoredKey") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(("invalid_input", "The request has a malformed flag.".into())),
        };
        let desc = get_provider_auth_descriptor(provider);
        let fields = desc.methods.endpoint.map(|e| e.fields).unwrap_or_default();
        for (k, v) in values {
            if !fields.iter().any(|f| f.id == *k) {
                return Err(("invalid_input", "The request has an unknown field.".into()));
            }
            let Some(s) = v.as_str() else {
                return Err(("invalid_input", "An endpoint value is malformed.".into()));
            };
            if s.is_empty() || s.len() > 2048 || s.trim() != s || has_control_chars(s) {
                return Err(("invalid_input", "An endpoint value is malformed.".into()));
            }
        }
        for f in &fields {
            if f.required && !values.contains_key(&f.id) {
                return Err(("invalid_input", format!("{} is required.", f.label)));
            }
        }
        let (env_url, _default_url, rule, env_first, keyless_mode) = endpoint_env_and_default(provider);
        let composed = compose_endpoint_url(provider, values).map_err(|(c, m)| (c, m.to_string()))?;
        let base_url = validate_endpoint_url(&composed, rule).map_err(|(c, m)| (c, m.to_string()))?;

        let Some(paths) = self.meta.paths.clone() else {
            return Err(("unavailable", "Provider setup needs a models.yml configuration file.".into()));
        };
        let db = AuthDb::new(&paths.agent_db());
        let rows_before: Vec<(i64, i64)> = db
            .list_all(provider)
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.id, r.revision))
            .collect();

        let mut root = read_models_yml_root(&paths.models_yml()).map_err(|(c, m)| (c, m.to_string()))?;
        let providers = root
            .entry("providers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(providers_map) = providers.as_object_mut() else {
            return Err(("provider_setup_failed", "Provider setup failed; the provider settings were not confirmed.".into()));
        };
        let existing = providers_map.get(provider).and_then(Value::as_object).cloned();
        if existing.as_ref().and_then(|e| e.get("baseUrl")).and_then(Value::as_str).is_some_and(|u| u.contains('?')) {
            return Err(("unsupported_endpoint", "This provider's current address has a ? part, so it can't be changed here.".into()));
        }
        let prior = if env_first {
            env_url.as_deref().or_else(|| existing.as_ref().and_then(|e| e.get("baseUrl")).and_then(Value::as_str))
        } else {
            existing.as_ref().and_then(|e| e.get("baseUrl")).and_then(Value::as_str).or(env_url.as_deref())
        };
        if !keep_stored_key
            && self.has_stored_key_for(provider)
            && let Some(prev) = prior
            && endpoint_origin(prev) != endpoint_origin(&base_url)
        {
            return Err(("credential_rebind_required", "Changing the endpoint origin requires keepStoredKey: true.".into()));
        }

        let mut next = existing.unwrap_or_default();
        next.insert("baseUrl".into(), json!(base_url));
        let host = url::Url::parse(&base_url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
        let remote = !is_direct_loopback_host(&host);
        if let Some(mode) = keyless_mode {
            let key_resolves = self.has_stored_key_for(provider)
                || next.get("apiKeyEnv").and_then(Value::as_str).is_some_and(|e| env_var_non_empty(e).is_some())
                || list_env_api_key_names(provider).iter().any(|e| env_var_non_empty(e).is_some());
            if key_resolves {
                if next.get("auth").and_then(Value::as_str) == Some("none") {
                    next.remove("auth");
                }
            } else if next.contains_key("apiKeyEnv") || next.contains_key("credential") {
                return Err((
                    "credential_required",
                    "This provider's settings name a key that isn't available. Save the key, or remove it from the provider's settings.".into(),
                ));
            } else if mode == "loopback" && remote {
                return Err((
                    "credential_required",
                    "This address isn't on this computer, so the provider needs an API key. Save one first.".into(),
                ));
            } else {
                next.entry("auth".to_string()).or_insert_with(|| json!("none"));
            }
            // #8285: 최종 커밋 직전 자격 행 변경 여부 재검증.
            if next.get("auth").and_then(Value::as_str) == Some("none") {
                let rows_after: Vec<(i64, i64)> = db
                    .list_all(provider)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| (r.id, r.revision))
                    .collect();
                if rows_after != rows_before || self.has_stored_key_for(provider) {
                    return Err(("busy", "This provider's credentials changed while saving. Try again.".into()));
                }
            }
        }
        providers_map.insert(provider.to_string(), Value::Object(next));
        write_models_yml_atomic(&paths.models_yml(), &root).map_err(|(c, m)| (c, m.to_string()))?;

        let mut out = object(json!({
            "provider": provider,
            "saved": true,
            "catalogRefreshed": true,
        }));
        if env_first && env_url.is_some() {
            out.insert("shadowedBy".into(), json!("env"));
        }
        Ok(Value::Object(out))
    }

    // ---- Session Revision (`session.revise`, C84) ----

    fn ctrl_session_revise(&mut self, input: &Map<String, Value>) -> Result<Value, (&'static str, String)> {
        let mut clean = input.clone();
        clean.shift_remove(super::host_lifecycle::REVISE_CAPABILITY_FIELD);
        let Some(parsed) = normalize_sdk_revision_input(&clean) else {
            return Err((
                "invalid_input",
                "Revision requires valid session and prompt IDs, and either a selection or bounded text and images.".into(),
            ));
        };
        if parsed.session_id() != self.session_id {
            return Err(("resource_gone", "The revision session or active branch has changed.".into()));
        }
        if self.active.is_some() || !self.queue.is_empty() || self.controls.operator.is_running() || self.meta.bash.is_running() {
            return Err(("busy", "Session is not idle for a prompt revision.".into()));
        }
        let entries = self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let target = entries
            .iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(parsed.entry_id()))
            .cloned();
        let Some(target) = target else {
            return Err((
                "invalid_input",
                "Revision requires valid session and prompt IDs, and either a selection or bounded text and images.".into(),
            ));
        };
        let is_user_msg = target.get("type").and_then(Value::as_str) == Some("message")
            && target.pointer("/message/role").and_then(Value::as_str) == Some("user");
        if !is_user_msg {
            return Err((
                "invalid_input",
                "Revision requires valid session and prompt IDs, and either a selection or bounded text and images.".into(),
            ));
        }

        // Remember current branch user entries before navigating.
        let current_leaf = self
            .controls
            .current_leaf
            .clone()
            .or_else(|| entries.last().and_then(|e| e.get("id")).and_then(Value::as_str).map(str::to_string));
        if let Some(leaf) = &current_leaf {
            for e in branch_to_leaf(&entries, leaf) {
                if e.get("type").and_then(Value::as_str) == Some("message")
                    && e.pointer("/message/role").and_then(Value::as_str) == Some("user")
                    && let Some(uid) = e.get("id").and_then(Value::as_str)
                {
                    self.controls.remembered_leaves.insert(uid.to_string(), leaf.clone());
                }
            }
        }

        match parsed {
            NormalizedRevisionInput::Select { session_id, entry_id } => {
                let leaf = find_selection_leaf(&entries, &entry_id, &self.controls.remembered_leaves);
                if !branch_has_assistant_after(&entries, &entry_id, &leaf) {
                    return Err((
                        "invalid_input",
                        "Revision requires valid session and prompt IDs, and either a selection or bounded text and images.".into(),
                    ));
                }
                if self.controls.current_leaf.as_deref() != Some(leaf.as_str()) {
                    self.controls.current_leaf = Some(leaf.clone());
                    self.controls.session_generation += 1;
                    self.runtime_ops.push(RuntimeOp::RestoreLeaf(Some(leaf.clone())));
                }
                Ok(json!({
                    "selected": true,
                    "status": "selected",
                    "sessionId": session_id,
                    "entryId": entry_id,
                    "leafEntryId": leaf,
                }))
            }
            NormalizedRevisionInput::Edit { session_id, entry_id, body, images } => {
                if let Some(leaf) = &current_leaf
                    && !branch_to_leaf(&entries, leaf).iter().any(|e| e.get("id").and_then(Value::as_str) == Some(entry_id.as_str()))
                {
                    return Err(("resource_gone", "The revision session or active branch has changed.".into()));
                }
                let parent_id = target.get("parentId").and_then(Value::as_str).map(str::to_string);
                self.controls.current_leaf = parent_id.clone();
                self.controls.session_generation += 1;
                self.runtime_ops.push(RuntimeOp::RestoreLeaf(parent_id));
                let image_blocks: Vec<ImageContent> = images
                    .unwrap_or_default()
                    .into_iter()
                    .map(|img| ImageContent { data: img.data, mime_type: img.mime_type })
                    .collect();
                let record = self.new_record(None);
                let message = user_message(body, image_blocks);
                self.queue.push_back(Pending {
                    conn: String::new(),
                    request_id: String::new(),
                    message,
                    record: Some(record),
                    responded: true,
                    volatile: true,
                });
                Ok(json!({
                    "sessionId": session_id,
                    "revised": true,
                    "entryId": entry_id,
                    "status": "accepted",
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_ledger_tracks_admitted_accepted_and_rejected_entries() {
        let mut ledger = PreflightAdmissionLedger::default();
        ledger.admitted("prompt", Some("r1"), "cmd-1", "turn-1");
        let admitted = ledger.lookup("prompt", Some("r1"), None).unwrap();
        assert_eq!(admitted["status"], "admitted");
        assert_eq!(admitted["receiptState"], "absent");
        assert_eq!(admitted["commandId"], "cmd-1");
        // Pair lookup also finds admitted entry
        assert_eq!(ledger.lookup("prompt", None, Some(("cmd-1", "turn-1"))).unwrap()["clientRef"], "r1");
        // Wrong kind returns None
        assert!(ledger.lookup("skill", Some("r1"), None).is_none());

        // model_not_selected is released without recording (#7872)
        ledger.rejected("prompt", Some("r1"), "model_not_selected", 1000);
        assert!(ledger.lookup("prompt", Some("r1"), None).is_none());

        // Real preflight rejection is recorded
        ledger.admitted("prompt", Some("r2"), "cmd-2", "turn-2");
        ledger.rejected("prompt", Some("r2"), "provider_unavailable", 2000);
        let rej = ledger.lookup("prompt", Some("r2"), None).unwrap();
        assert_eq!(rej["status"], "failed");
        assert_eq!(rej["receiptState"], "missing");
        assert_eq!(rej["terminalAt"], 2000);
        assert_eq!(rej["error"]["code"], "provider_unavailable");

        // Accepted clears pending
        ledger.admitted("prompt", Some("r3"), "cmd-3", "turn-3");
        ledger.accepted("prompt", Some("r3"));
        assert!(ledger.lookup("prompt", Some("r3"), None).is_none());
    }

    #[test]
    fn utf16_surrogate_cursor_validation_rejects_mid_surrogate() {
        // 😀 is U+1F600 (2 UTF-16 code units, 4 UTF-8 bytes)
        let s = "a😀b";
        assert_eq!(utf16_offset_to_byte(s, 0), Some(0));
        assert_eq!(utf16_offset_to_byte(s, 1), Some(1));
        assert_eq!(utf16_offset_to_byte(s, 2), None, "cursor inside surrogate pair must be rejected");
        assert_eq!(utf16_offset_to_byte(s, 3), Some(5));
        assert_eq!(utf16_offset_to_byte(s, 4), Some(6));
        assert_eq!(utf16_offset_to_byte(s, 5), None);
    }

    #[test]
    fn sensitive_paths_and_operator_commands_validate_strictly() {
        assert!(is_sensitive_path(".env"));
        assert!(is_sensitive_path("sub/.env.local"));
        assert!(is_sensitive_path("keys/server.pem"));
        assert!(is_sensitive_path(".gjc/agent.db"));
        assert!(!is_sensitive_path("src/main.rs"));

        let parsed = parse_operator_command(&object(json!({"text": "!!echo hi"}))).unwrap();
        assert_eq!(parsed, ("bash", "echo hi".to_string(), true));
        let py = parse_operator_command(&object(json!({"text": "$print(1)"}))).unwrap();
        assert_eq!(py, ("python", "print(1)".to_string(), false));
        assert!(parse_operator_command(&object(json!({"text": "echo hi"}))).is_err());
        assert!(parse_operator_command(&object(json!({"text": "!   "}))).is_err());
        assert!(parse_operator_command(&object(json!({"text": "!hi\0"}))).is_err());
    }

    #[test]
    fn endpoint_url_rules_match_upstream() {
        assert!(validate_endpoint_url("https://api.example.com/v1", "https").is_ok());
        assert!(validate_endpoint_url("http://api.example.com/v1", "https").is_err());
        assert!(validate_endpoint_url("http://api.example.com/v1", "https-or-loopback").is_err());
        assert!(validate_endpoint_url("http://127.0.0.1:8080/v1", "https-or-loopback").is_ok());
        assert!(validate_endpoint_url("http://127.0.0.1:8080/v1", "loopback").is_ok());
        assert!(validate_endpoint_url("https://api.example.com/v1?key=1", "https").is_err());
        assert!(validate_endpoint_url("https://api.example.com/v1#frag", "https").is_err());
        assert!(validate_endpoint_url("https://user:pass@api.example.com/v1", "https").is_err());
    }

    #[test]
    fn capture_and_restore_session_view_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("s.jsonl");
        let mut sm = gjc_session::SessionManager::create_at(&file, tmp.path());
        let id1 = sm.append_raw_entry("message", vec![("message", json!({"role": "user", "content": "hi"}))]).unwrap();
        let _id2 = sm.append_raw_entry("message", vec![("message", json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]}))]).unwrap();
        let view1 = SdkSessionView { session_id: sm.session_id().to_string(), leaf_entry_id: Some(id1.clone()) };
        let restored = restore_session_view(&mut sm, &view1, false).unwrap();
        assert_eq!(restored.leaf_entry_id.as_deref(), Some(id1.as_str()));
        assert_eq!(sm.leaf_id(), Some(id1.as_str()));
        let captured = capture_session_view(&sm, false).unwrap();
        assert_eq!(captured, view1);
        assert_eq!(capture_session_view(&sm, true).unwrap_err().0, "busy");
        let wrong = SdkSessionView { session_id: "other".into(), leaf_entry_id: None };
        assert_eq!(restore_session_view(&mut sm, &wrong, false).unwrap_err().0, "resource_gone");
    }
}

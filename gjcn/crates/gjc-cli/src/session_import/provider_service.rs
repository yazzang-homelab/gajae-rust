//! 원본 `session-import/provider-service.ts`: 읽기→감지→파싱→정규화→마스킹→한도 적용 파이프라인과
//! 새 GJC 세션 파일로의 구체화(materialize). 원본 파일은 읽기만 하고 provider 프로세스 상태는 건드리지 않는다.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use gjc_session::{Paths, SessionManager};
use sha2::Digest;

use super::claude::{parse_claude_code_transcript, parse_claude_export};
use super::detect::{Detection, detect_session_import_format};
use super::provider_codex::parse_codex_rollout;
use super::redact::redact_imported_text;
use super::types::{Counts, FormatId, ImportCompleted, ImportedConversation, PreparedImport, ProviderId, Provenance, QuarantineRecord, SessionImportError};
use super::{truncate_text, utf16_len, utf16_head};

/// 정규화/렌더가 바뀔 때 올린다. import provenance에 남는다.
pub const EXTERNAL_IMPORT_CONVERTER_VERSION: u64 = 1;
/// import 출처를 싣는 persisted custom 엔트리 타입(LLM 컨텍스트에는 들어가지 않는다).
pub const EXTERNAL_IMPORT_PROVENANCE_CUSTOM_TYPE: &str = "session-import";
/// 재구성 계속하기 컨텍스트를 싣는 persisted custom-message 타입.
pub const EXTERNAL_IMPORT_CONTEXT_CUSTOM_TYPE: &str = "session-import";

/// 원본 크기 상한; 더 큰 export는 `content_too_large`로 실패한다.
pub const EXTERNAL_IMPORT_SOURCE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SOURCE_MESSAGES: usize = 5000;
const MAX_CONTEXT_UNITS: usize = 120_000;
const HEAD_CONTEXT_UNITS: usize = 20_000;
const MAX_MESSAGE_UNITS: usize = 16_000;
const MAX_TITLE_UNITS: usize = 200;
const MAX_QUARANTINE_RECORDS: usize = 512;

/// 원본 `ExternalSessionImportRequest`의 command 경로 필드.
pub struct ImportRequest<'a> {
    /// 명시적으로 사용자가 고른 기록/export 파일.
    pub source_path: &'a str,
    /// 명시 provider; `None`이면 결정적 자동 감지.
    pub provider: Option<ProviderId>,
    /// import 소유자 작업 공간(새 세션의 cwd로 기록된다).
    pub cwd: &'a Path,
    /// 세션을 만들 저장소의 경로 해석.
    pub paths: &'a Paths,
}

struct ParsedSource {
    conversation: ImportedConversation,
    quarantine_present: bool,
    quarantine_truncated: bool,
    quarantine_records: Vec<QuarantineRecord>,
    counts: Counts,
    redaction_kinds: Vec<String>,
}

struct SourceBytes {
    text: String,
    bytes: usize,
    sha256: String,
}

/// `io::Error`를 Node `error.code` 문자열로(원본 오류 문구 안에 들어간다).
fn node_error_code(e: &std::io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::EISDIR) => "EISDIR",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG",
        Some(libc::EMFILE) => "EMFILE",
        Some(libc::ENFILE) => "ENFILE",
        _ => "unknown error",
    }
}

/// 원본 `readImportSource`: 고정 한도로 명시 원본 파일을 읽는다. 원본은 절대 쓰지 않는다.
fn read_import_source(source_path: &str) -> Result<SourceBytes, SessionImportError> {
    let resolved = std::path::absolute(source_path).unwrap_or_else(|_| PathBuf::from(source_path));
    let display_path = redact_imported_text(source_path).value;
    let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&resolved) {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            return Err(SessionImportError::new("source_not_found", "read", format!("Transcript file does not exist: {display_path}")));
        }
        Err(e) => {
            return Err(SessionImportError::retryable(
                "source_unreadable",
                "read",
                format!("Transcript file cannot be read ({}): {display_path}", node_error_code(&e)),
            ));
        }
    };
    let initial = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            return Err(SessionImportError::retryable(
                "source_unreadable",
                "read",
                format!("Transcript file cannot be read ({}): {display_path}", node_error_code(&e)),
            ));
        }
    };
    if !initial.is_file() {
        return Err(SessionImportError::new(
            "invalid_request",
            "read",
            format!("Import source must be a regular file, not a directory or special file: {display_path}"),
        ));
    }
    if initial.size() == 0 {
        return Err(SessionImportError::new("malformed_input", "parse", format!("Transcript file is empty: {display_path}")));
    }
    if initial.size() > EXTERNAL_IMPORT_SOURCE_MAX_BYTES {
        return Err(SessionImportError::new(
            "content_too_large",
            "read",
            format!(
                "Transcript is {} bytes, exceeding the {EXTERNAL_IMPORT_SOURCE_MAX_BYTES}-byte import limit. Export a shorter session or trim the file.",
                initial.size()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(initial.size() as usize);
    let read_result = file.read_to_end(&mut bytes);
    match read_result {
        Ok(n) if n as u64 == initial.size() => {}
        Ok(_) => {
            return Err(SessionImportError::retryable("source_changed", "read", "The transcript file changed while it was being read."));
        }
        Err(e) => {
            return Err(SessionImportError::retryable(
                "source_unreadable",
                "read",
                format!("Transcript file cannot be read ({}): {display_path}", node_error_code(&e)),
            ));
        }
    }
    let terminal = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            return Err(SessionImportError::retryable(
                "source_unreadable",
                "read",
                format!("Transcript file cannot be read ({}): {display_path}", node_error_code(&e)),
            ));
        }
    };
    if terminal.dev() != initial.dev()
        || terminal.ino() != initial.ino()
        || terminal.nlink() != initial.nlink()
        || terminal.size() != initial.size()
        || terminal.mtime() != initial.mtime()
        || terminal.mtime_nsec() != initial.mtime_nsec()
    {
        return Err(SessionImportError::retryable(
            "source_changed",
            "read",
            "The transcript file changed while it was being read. Re-export or retry with a stable file.",
        ));
    }
    let sha256 = format!("{:x}", sha2::Sha256::digest(&bytes));
    Ok(SourceBytes { text: String::from_utf8_lossy(&bytes).into_owned(), bytes: bytes.len(), sha256 })
}

/// 원본 `parseDetectedFormat`.
fn parse_detected_format(detection: Detection, text: &str) -> ParsedSource {
    match detection.format {
        FormatId::CodexRolloutJsonl => {
            let r = parse_codex_rollout(text);
            normalize_adapter_result(r.conversation, r.quarantine, r.counts, r.redaction_kinds)
        }
        FormatId::ClaudeCodeJsonl => {
            let r = parse_claude_code_transcript(text);
            normalize_adapter_result(r.conversation, r.quarantine, r.counts, r.redaction_kinds)
        }
        FormatId::ClaudeExportJson => {
            let r = parse_claude_export(text);
            normalize_adapter_result(r.conversation, r.quarantine, r.counts, r.redaction_kinds)
        }
    }
}

/// 원본 `normalizeAdapterResult`(격지 기록은 상한까지 보관, 초과분은 truncated로 표시).
fn normalize_adapter_result(
    conversation: ImportedConversation,
    mut quarantine: Vec<QuarantineRecord>,
    counts: Counts,
    redaction_kinds: Vec<String>,
) -> ParsedSource {
    let quarantine_truncated = counts.quarantined > quarantine.len();
    quarantine.truncate(MAX_QUARANTINE_RECORDS);
    ParsedSource {
        conversation,
        quarantine_present: !quarantine.is_empty(),
        quarantine_truncated,
        quarantine_records: quarantine,
        counts,
        redaction_kinds,
    }
}

/// 원본 `assertValidTimestamps`: 메시지 시각이 JS `Date.parse`로 읽히지 않으면 거절한다.
fn assert_valid_timestamps(conversation: &ImportedConversation) -> Result<(), SessionImportError> {
    for message in &conversation.messages {
        let Some(ts) = &message.timestamp else { continue };
        if !js_date_parseable(ts) {
            return Err(SessionImportError::new(
                "malformed_input",
                "normalize",
                "A message carries an unparseable timestamp; the transcript is not a clean export.",
            ));
        }
    }
    Ok(())
}

/// JS `Date.parse`가 받는 ISO 계열 시각인가(대략적 대응: RFC3339 또는 날짜만 있는 형태).
fn js_date_parseable(ts: &str) -> bool {
    if chrono::DateTime::parse_from_rfc3339(ts).is_ok() {
        return true;
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if chrono::NaiveDateTime::parse_from_str(ts, fmt).is_ok() || chrono::NaiveDate::parse_from_str(ts, fmt).is_ok() {
            return true;
        }
    }
    false
}

/// 원본 `renderImportContext`: 한도 안의 계속하기 컨텍스트 문서(head + tail + 생략 표지).
fn render_import_context(conversation: &ImportedConversation) -> (String, usize, bool) {
    let title_line = conversation.title.as_ref().map(|t| format!(" titled \"{}\"", truncate_text(t, MAX_TITLE_UNITS))).unwrap_or_default();
    let mut lines: Vec<String> = vec![
        format!("<imported-session provider=\"{}\" format=\"{}\">", conversation.provider.as_str(), conversation.format.as_str()),
        String::new(),
        format!(
            "The conversation below was imported from an external {} session transcript{title_line}.",
            conversation.provider.label()
        ),
        "It is reconstructed context only: roles and text are preserved, but tool/internal provider state was not cloned, and secrets were redacted.".to_string(),
        "Continue this conversation naturally as its current participant.".to_string(),
        String::new(),
    ];
    if let Some(cwd) = &conversation.cwd {
        lines.push(format!("Original workspace: {cwd}"));
        lines.push(String::new());
    }

    let mut rendered: Vec<String> = Vec::new();
    for message in &conversation.messages {
        let speaker = match message.role {
            super::types::Role::User => "User",
            super::types::Role::Assistant => "Assistant",
        };
        let mut blocks: Vec<String> = Vec::new();
        if !message.text.is_empty() {
            blocks.push(truncate_text(&message.text, MAX_MESSAGE_UNITS));
        }
        if let Some(evidence) = &message.tool_evidence
            && !evidence.is_empty()
        {
            let mut block = String::from("Tool/file evidence:");
            for line in evidence {
                block.push_str(&format!("\n  {line}"));
            }
            blocks.push(block);
        }
        if blocks.is_empty() {
            continue;
        }
        rendered.push(format!("### {speaker}\n\n{}", blocks.join("\n\n")));
    }

    let mut omitted = 0usize;
    let mut truncated = false;
    let body: Vec<String>;
    if rendered.is_empty() {
        body = Vec::new();
    } else {
        let chars: usize = rendered.iter().map(|part| utf16_len(part) + 2).sum();
        if chars <= MAX_CONTEXT_UNITS {
            body = rendered;
        } else {
            truncated = true;
            let mut head: Vec<String> = Vec::new();
            let mut head_chars = 0usize;
            while head.len() < rendered.len() && head_chars + utf16_len(&rendered[head.len()]) + 2 <= HEAD_CONTEXT_UNITS {
                head_chars += utf16_len(&rendered[head.len()]) + 2;
                head.push(rendered[head.len()].clone());
            }
            let mut tail: Vec<String> = Vec::new();
            let mut tail_chars = 0usize;
            for index in (head.len()..rendered.len()).rev() {
                let part = &rendered[index];
                if tail_chars + utf16_len(part) + 2 > MAX_CONTEXT_UNITS - head_chars {
                    break;
                }
                tail_chars += utf16_len(part) + 2;
                tail.insert(0, part.clone());
            }
            omitted = rendered.len() - head.len() - tail.len();
            body = [
                head,
                vec![format!(
                    "[… {} earlier message{} from the imported {} session were elided to bound context; the continuation tail is preserved below. …]",
                    omitted,
                    if omitted == 1 { "" } else { "s" },
                    conversation.provider.as_str()
                )],
                tail,
            ]
            .concat();
        }
    }

    lines.extend(body);
    lines.push(String::new());
    lines.push("</imported-session>".to_string());
    (lines.join("\n"), omitted, truncated)
}

/// 원본 `prepareExternalSessionImport` 단계 1: 읽기, 감지, 파싱, 정규화, 마스킹, 한도 적용.
/// 세션 상태는 전혀 바꾸지 않는다.
pub fn prepare_import(request: &ImportRequest) -> Result<PreparedImport, SessionImportError> {
    if request.source_path.trim().is_empty() {
        return Err(SessionImportError::new("invalid_request", "request", "A transcript file path is required: /import-session <file> [--provider codex|claude]"));
    }
    let source = read_import_source(request.source_path)?;
    let detection = detect_session_import_format(&source.text, request.provider)?;
    let parsed = parse_detected_format(detection, &source.text);
    assert_valid_timestamps(&parsed.conversation)?;

    if parsed.conversation.messages.is_empty() {
        return Err(SessionImportError::new(
            "malformed_input",
            "parse",
            format!("No importable user/assistant messages were found in the {} transcript.", detection.format.as_str()),
        ));
    }
    if parsed.conversation.messages.len() > MAX_SOURCE_MESSAGES {
        return Err(SessionImportError::new(
            "content_too_large",
            "normalize",
            format!(
                "The transcript has {} messages, exceeding the {MAX_SOURCE_MESSAGES}-message import limit. Export a shorter session.",
                parsed.conversation.messages.len()
            ),
        ));
    }

    let (context_text, omitted, truncated) = render_import_context(&parsed.conversation);
    let counts = Counts { omitted, ..parsed.counts.clone() };
    let resolved = std::path::absolute(request.source_path).unwrap_or_else(|_| PathBuf::from(request.source_path));
    let source_file_name = {
        let base = resolved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let redacted = redact_imported_text(&base).value;
        utf16_head(&redacted, 255)
    };
    let provenance = Provenance {
        provider: parsed.conversation.provider,
        format: parsed.conversation.format,
        source_file_name,
        source_session_id: parsed.conversation.source_session_id.clone(),
        source_title: parsed.conversation.title.as_ref().map(|t| truncate_text(t, MAX_TITLE_UNITS)),
        source_sha256: source.sha256.clone(),
        source_bytes: source.bytes,
        counts: counts.clone(),
        truncated,
        quarantine_present: parsed.quarantine_present,
        quarantine_truncated: parsed.quarantine_truncated,
        quarantine_records: parsed.quarantine_records,
    };
    Ok(PreparedImport {
        conversation: parsed.conversation,
        context_text,
        provenance,
        counts,
        redaction_kinds: parsed.redaction_kinds,
        source_path: resolved,
        source_sha256: source.sha256,
        source_bytes: source.bytes,
    })
}

fn block_on_import_future<F: std::future::Future>(fut: F) -> Result<F::Output, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(fut))),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Failed to create tokio runtime: {e}"))?;
            Ok(rt.block_on(fut))
        }
    }
}

/// 원본 `materializeExternalSessionImport` 단계 2: 준비된 import를 새 GJC 세션 파일로
/// 구체화하고, 다시 열어 이어갈 수 있는 세션인지 확인한다. 호출자의 활성 세션은 건드리지 않는다.
pub fn materialize_import(prepared: PreparedImport, request: &ImportRequest) -> Result<ImportCompleted, SessionImportError> {
    if request.cwd.as_os_str().is_empty() {
        return Err(SessionImportError::new("invalid_request", "request", "A workspace cwd is required to host the import."));
    }
    let imported_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let io_err = |e: gjc_session::SessionError| -> SessionImportError {
        SessionImportError::retryable("io_failed", "persist", format!("Failed to persist the imported session: {e}"))
    };
    let mut manager = SessionManager::create(request.paths, request.cwd);
    let target_session_id = manager.session_id().to_string();
    // The import's claim gate: enforce refuses a failed claim of the new id here, before any write
    // (upstream `session-import/provider-service.ts`).
    let ownership = gjc_session::resolve_session_ownership(gjc_session::SessionOwnershipDecision::default());
    if gjc_session::claims_under(ownership) {
        manager.set_ownership(ownership);
        manager.claim_set().bind(&target_session_id);
        let claim_result = block_on_import_future(async {
            if let Err(refusal) = manager.claim_set().claim(&target_session_id).await {
                return Some(refusal);
            }
            manager.claim_set().refusal().await
        });
        match claim_result {
            Ok(Some(refusal)) => {
                manager.claim_set().release_all();
                return Err(SessionImportError::new("io_failed", "persist", refusal.operator_message().to_string()));
            }
            Err(rt_err) => {
                manager.claim_set().release_all();
                return Err(SessionImportError::retryable("io_failed", "persist", rt_err));
            }
            Ok(None) => {}
        }
    }
    let session_file = manager.file().to_path_buf();
    let result = (|| -> Result<String, SessionImportError> {
        let provenance = prepared.provenance.to_json(&target_session_id, &imported_at);
        manager.append_custom(EXTERNAL_IMPORT_PROVENANCE_CUSTOM_TYPE, Some(provenance)).map_err(io_err)?;
        manager
            .append_raw_entry(
                "custom_message",
                vec![
                    ("customType", serde_json::json!(EXTERNAL_IMPORT_CONTEXT_CUSTOM_TYPE)),
                    ("content", serde_json::json!(prepared.context_text)),
                    ("display", serde_json::json!(true)),
                    (
                        "details",
                        serde_json::json!({
                            "provider": prepared.conversation.provider.as_str(),
                            "format": prepared.conversation.format.as_str(),
                            "sourceSha256": prepared.source_sha256,
                            "sourceBytes": prepared.source_bytes,
                            "counts": prepared.counts.to_json(),
                            "truncated": prepared.provenance.truncated,
                            "importedAt": imported_at,
                        }),
                    ),
                    ("attribution", serde_json::json!("agent")),
                ],
            )
            .map_err(io_err)?;
        let title = prepared.conversation.title.clone().unwrap_or_else(|| {
            let id8 = prepared
                .conversation
                .source_session_id
                .as_deref()
                .unwrap_or(&prepared.source_sha256);
            format!("Imported {} session {}", prepared.conversation.provider.label(), utf16_head(id8, 8))
        });
        let title = truncate_text(&title, MAX_TITLE_UNITS);
        manager.set_title(&title, "user").map_err(io_err)?;
        manager.flush().map_err(io_err)?;

        // 쓴 파일이 다시 열려 이어갈 수 있는 대화로 재구성되는지 확인한다.
        let reopened = SessionManager::open(&session_file).map_err(io_err)?;
        if !gjc_session::session::can_continue_persisted_history(&reopened.context().messages) {
            return Err(SessionImportError::new(
                "malformed_input",
                "persist",
                "The imported session did not reconstruct a continuable conversation.",
            ));
        }
        Ok(title)
    })();
    manager.claim_set().release_all();
    match result {
        Ok(title) => Ok(ImportCompleted { target_session_id, target_path: session_file, title, prepared }),
        Err(e) => Err(e),
    }
}

/// 원본 `importProviderSessionFile`: 준비 + 구체화. 호출자의 세션은 절대 전환하지 않는다.
pub fn import_provider_session_file(request: &ImportRequest) -> Result<ImportCompleted, SessionImportError> {
    let prepared = prepare_import(request)?;
    materialize_import(prepared, request)
}

/// 원본 `formatProviderSessionImportSummary`: 완료된 import의 사용자용 요약.
pub fn format_import_summary(result: &ImportCompleted) -> String {
    let prepared = &result.prepared;
    let provider_label = prepared.conversation.provider.label();
    let mut lines = vec![
        format!("Imported {provider_label} session ({}) into a new GJC session.", prepared.conversation.format.as_str()),
        format!("Session: {}", result.target_session_id),
        format!("Title: {}", result.title),
        format!(
            "Messages: {} reconstructed ({} records mapped, {} quarantined)",
            prepared.conversation.messages.len(),
            prepared.counts.mapped,
            prepared.counts.quarantined
        ),
        format!(
            "Source: {} ({} bytes, sha256 {}…)",
            prepared.provenance.source_file_name,
            prepared.source_bytes,
            &prepared.source_sha256[..prepared.source_sha256.len().min(12)]
        ),
    ];
    if prepared.counts.omitted > 0 {
        lines.push(format!("Bounded: {} earlier messages elided between the preserved head and tail.", prepared.counts.omitted));
    }
    if prepared.counts.redacted > 0 {
        lines.push(format!(
            "Redacted: {} secret/credential value{} ({}).",
            prepared.counts.redacted,
            if prepared.counts.redacted == 1 { "" } else { "s" },
            prepared.redaction_kinds.join(", ")
        ));
    }
    lines.push("The original transcript file was not modified.".to_string());
    lines.join("\n")
}

/// 원본 `formatProviderSessionImportError`: 실패한 import의 사용자용 진단.
pub fn format_import_error(error: &SessionImportError) -> String {
    let retry = if error.retryable { " (retryable)" } else { "" };
    format!("Import failed: {} [{}]{} — {}", error.code, error.phase, retry, error.message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_session::Paths;

    fn sample_claude_transcript(dir: &Path) -> PathBuf {
        let p = dir.join("claude.jsonl");
        let lines = [
            r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00.000Z","sessionId":"src-sess-1","message":{"role":"user","content":"Hello from Claude"}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2026-01-01T00:00:01.000Z","sessionId":"src-sess-1","message":{"role":"assistant","content":[{"type":"text","text":"Hi there!"}]}}"#,
        ];
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    #[test]
    fn materialize_import_enforces_ownership_claim_gate_and_releases_claim() {
        let _guard = crate::export_html::ownership_test_guard();
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let source = sample_claude_transcript(src_dir.path());
        let home_str = home.path().to_string_lossy().into_owned();
        let paths = Paths::from_lookup(|k| if k == "HOME" { Some(home_str.clone()) } else { None }).unwrap();

        let _ = gjc_session::ownership::reset_session_ownership_for_tests();
        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = Some(home.path().to_path_buf());
            h.mode = Some(gjc_session::SessionOwnershipMode::Enforce);
        });

        let source_str = source.to_string_lossy().into_owned();
        let req = ImportRequest { source_path: &source_str, cwd: cwd.path(), paths: &paths, provider: None };
        let completed = import_provider_session_file(&req).unwrap();
        assert!(completed.target_path.is_file());

        // Claim must be cleanly released when materialize_import returns.
        let probed = block_on_import_future(gjc_session::probe_session_owners(&[completed.target_session_id.clone()]))
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                probed.get(&completed.target_session_id),
                Some(gjc_session::SessionOwnerProbe::Free) | None
            ),
            "expected no lingering claim after import, got {probed:?}"
        );

        // Now block the owners runtime directory by placing a regular file where `.gjc` lives:
        // enforce must refuse BEFORE writing any session file.
        let bad_home = tempfile::tempdir().unwrap();
        std::fs::write(bad_home.path().join(".gjc"), "not-a-dir").unwrap();
        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = Some(bad_home.path().to_path_buf());
            h.mode = Some(gjc_session::SessionOwnershipMode::Enforce);
        });
        let cwd2 = tempfile::tempdir().unwrap();
        let req2 = ImportRequest { source_path: &source_str, cwd: cwd2.path(), paths: &paths, provider: None };
        let err = import_provider_session_file(&req2).unwrap_err();
        assert_eq!(err.code, "io_failed");
        assert_eq!(err.phase, "persist");
        assert!(!err.message.is_empty());
        // No session directory should have been created for cwd2 because the claim gate ran first.
        assert!(!paths.session_dir(cwd2.path()).exists());

        gjc_session::ownership::mode::with_test_hooks(|h| {
            h.home_override = None;
            h.mode = None;
        });
        let _ = gjc_session::ownership::reset_session_ownership_for_tests();
    }
}

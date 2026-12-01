//! 원본 `session-import/types.ts`: provider 중립 IR과 오류·카운트·출처(provenance) 계약.

use serde_json::{Map, Value, json};

/// 원본 `SessionImportProviderId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderId {
    Codex,
    Claude,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }
    /// 요약·제목에 쓰는 표기(원본의 `Codex`/`Claude` 삼항).
    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            _ => None,
        }
    }
}

/// 원본 `SessionImportFormatId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatId {
    CodexRolloutJsonl,
    ClaudeCodeJsonl,
    ClaudeExportJson,
}

impl FormatId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CodexRolloutJsonl => "codex-rollout-jsonl",
            Self::ClaudeCodeJsonl => "claude-code-jsonl",
            Self::ClaudeExportJson => "claude-export-json",
        }
    }
}

/// 원본 `ImportedMessage.role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// 원본 `ImportedMessage`.
#[derive(Debug, Clone)]
pub struct ImportedMessage {
    pub role: Role,
    /// 보이는 텍스트(도구 증거만 있으면 비어 있을 수 있다).
    pub text: String,
    /// 원본 레코드가 실어 온 ISO-8601 시각.
    pub timestamp: Option<String>,
    /// 이미 마스킹된 도구/파일 증거 줄(텍스트 뒤에 인라인으로 렌더된다).
    pub tool_evidence: Option<Vec<String>>,
}

/// 원본 `ImportedConversation`.
#[derive(Debug)]
pub struct ImportedConversation {
    pub provider: ProviderId,
    pub format: FormatId,
    pub source_session_id: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub messages: Vec<ImportedMessage>,
}

/// 원본 `SessionImportError`(code·phase·retryable·message; limitBytes·observedBytes는
/// 사용자 문구에 들어가지 않아 들지 않는다).
#[derive(Debug)]
pub struct SessionImportError {
    pub code: &'static str,
    pub phase: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl SessionImportError {
    pub fn new(code: &'static str, phase: &'static str, message: impl Into<String>) -> Self {
        Self { code, phase, message: message.into(), retryable: false }
    }
    pub fn retryable(code: &'static str, phase: &'static str, message: impl Into<String>) -> Self {
        Self { code, phase, message: message.into(), retryable: true }
    }
}

impl std::fmt::Display for SessionImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SessionImportError {}

/// 원본 `ImportQuarantineRecord`(본문은 절대 싣지 않는다).
#[derive(Debug, Clone)]
pub struct QuarantineRecord {
    /// 원본의 1-based 레코드/줄 번호.
    pub record: usize,
    pub byte_length: usize,
    pub sha256: String,
    /// `invalid_json` | `unknown_record` | `missing_fields` | `oversized_record`.
    pub reason: &'static str,
}

/// 원본 `SessionImportCounts`.
#[derive(Debug, Clone, Default)]
pub struct Counts {
    pub mapped: usize,
    pub quarantined: usize,
    pub redacted: usize,
    pub omitted: usize,
}

impl Counts {
    pub fn to_json(&self) -> Value {
        json!({"mapped": self.mapped, "quarantined": self.quarantined, "redacted": self.redacted, "omitted": self.omitted})
    }
}

/// 원본 `PreparedSessionImport.provenance`의 target/importedAt를 뺀 부분.
/// `to_json`이 원본 `SessionImportProvenance`의 키 순서 그대로 만든다.
#[derive(Debug)]
pub struct Provenance {
    pub provider: ProviderId,
    pub format: FormatId,
    /// 명시 원본 파일의 basename(전체 경로는 절대 아님).
    pub source_file_name: String,
    pub source_session_id: Option<String>,
    pub source_title: Option<String>,
    pub source_sha256: String,
    pub source_bytes: usize,
    pub counts: Counts,
    pub truncated: bool,
    pub quarantine_present: bool,
    pub quarantine_truncated: bool,
    pub quarantine_records: Vec<QuarantineRecord>,
}

impl Provenance {
    /// 원본 `{...prepared.provenance, targetSessionId, importedAt}` 순서.
    pub fn to_json(&self, target_session_id: &str, imported_at: &str) -> Value {
        let mut data = Map::new();
        data.insert("schemaVersion".into(), json!(1));
        data.insert("customType".into(), json!("session-import"));
        data.insert("provider".into(), json!(self.provider.as_str()));
        data.insert("format".into(), json!(self.format.as_str()));
        data.insert("sourceFileName".into(), json!(self.source_file_name));
        if let Some(id) = &self.source_session_id {
            data.insert("sourceSessionId".into(), json!(id));
        }
        if let Some(title) = &self.source_title {
            data.insert("sourceTitle".into(), json!(title));
        }
        data.insert("sourceSha256".into(), json!(self.source_sha256));
        data.insert("sourceBytes".into(), json!(self.source_bytes));
        data.insert("converterVersion".into(), json!(super::provider_service::EXTERNAL_IMPORT_CONVERTER_VERSION));
        data.insert("sanitizerVersion".into(), json!(super::redact::IMPORT_SANITIZER_VERSION));
        data.insert("counts".into(), self.counts.to_json());
        data.insert("truncated".into(), json!(self.truncated));
        data.insert(
            "quarantine".into(),
            json!({
                "present": self.quarantine_present,
                "truncated": self.quarantine_truncated,
                "records": self.quarantine_records.iter().map(|r| json!({
                    "record": r.record,
                    "byteLength": r.byte_length,
                    "sha256": r.sha256,
                    "reason": r.reason,
                })).collect::<Vec<_>>(),
            }),
        );
        data.insert("targetSessionId".into(), json!(target_session_id));
        data.insert("importedAt".into(), json!(imported_at));
        Value::Object(data)
    }
}

/// 원본 `PreparedSessionImport`.
#[derive(Debug)]
pub struct PreparedImport {
    pub conversation: ImportedConversation,
    /// `custom_message` 엔트리에 들어가는 렌더된 계속하기 컨텍스트.
    pub context_text: String,
    pub provenance: Provenance,
    pub counts: Counts,
    /// 발동한 마스킹 규칙 id의 집합(사용자 요약용, 정렬됨).
    pub redaction_kinds: Vec<String>,
    /// 원본 `sourcePath`(resolve된 절대 경로). 세션 전환 호출자와 테스트가 읽는다.
    #[allow(dead_code)]
    pub source_path: std::path::PathBuf,
    pub source_sha256: String,
    pub source_bytes: usize,
}

/// 원본 `SessionImportCompleted`.
#[derive(Debug)]
pub struct ImportCompleted {
    pub target_session_id: String,
    /// 원본 `targetPath`. 세션 전환 호출자와 테스트가 읽는다.
    #[allow(dead_code)]
    pub target_path: std::path::PathBuf,
    pub title: String,
    pub prepared: PreparedImport,
}

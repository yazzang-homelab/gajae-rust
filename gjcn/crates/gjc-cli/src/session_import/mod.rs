//! `/import-session`: Codex·Claude 대화 기록을 새 GJC 세션으로 가져온다(원본 `session-import/`, issue #3709).
//!
//! 이식한 파일 구성은 원본을 따른다: `command.rs`(command.ts), `provider_service.rs`(provider-service.ts),
//! `detect.rs`, `provider_codex.rs`(provider-codex.ts), `claude.rs`, `redact.rs`, `types.rs`.
//! 원본의 `service.ts`·`codex.ts`(관리형 스토리지 원자 게시를 쓰는 별도 Codex 배치 임포터)는
//! `/import-session`이 쓰지 않아 이식하지 않는다.

mod claude;
mod command;
mod detect;
mod provider_codex;
mod provider_service;
pub(crate) mod redact;
mod types;

pub use command::{ImportOutcome, run_session_import_command};
pub use provider_service::format_import_summary;
pub(crate) use provider_service::{ImportRequest, prepare_import};
pub(crate) use types::{ProviderId, Role};

use std::collections::BTreeSet;

use self::redact::redact_imported_text;
use self::types::{Counts, ImportedMessage, QuarantineRecord};
use sha2::Digest;

/// JS 문자열 길이(UTF-16 코드 단위)에 맞춘 길이. 원본의 모든 문자수 한도는 이 단위다.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `text.slice(0, n)`: 앞 `n` UTF-16 코드 단위. BMP 밖 문자가 경계를
/// 가르면 JS는 상위 대행자만 남기지만 Rust `String`은 표현할 수 없어 그 문자를 버린다.
fn utf16_head(s: &str, units: usize) -> String {
    let mut taken = 0usize;
    let mut end = s.len();
    for (i, c) in s.char_indices() {
        let u = c.len_utf16();
        if taken + u > units {
            end = i;
            break;
        }
        taken += u;
    }
    s[..end].to_string()
}

/// 원본 `truncateText`: `text.length <= max`면 그대로, 아니면 `max-1` 단위 + `…`.
fn truncate_text(text: &str, max_units: usize) -> String {
    if utf16_len(text) <= max_units {
        return text.to_string();
    }
    format!("{}…", utf16_head(text, max_units - 1))
}

/// 두 어댑터가 공유하는 한도 안의 한 줄 증거(원본 `boundEvidence`):
/// 공백을 한 칸으로 접고 400 UTF-16 단위를 넘으면 자른다.
fn bound_evidence(text: &str) -> String {
    static WS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\s+").expect("regex"));
    let single = WS.replace_all(text, " ");
    let single = single.trim();
    if utf16_len(single) <= 400 {
        return single.to_string();
    }
    format!("{}…", utf16_head(single, 399))
}

/// 원본 어댑터들의 공통 sink: 매핑된 메시지 조립 + 도구 증거 수집 + 격리 기록.
/// codex.ts의 인라인 클로저들과 claude.ts의 `ParseSink`가 같은 동작을 하므로 하나로 둔다.
pub(crate) struct ImportSink {
    pub messages: Vec<ImportedMessage>,
    pub quarantine: Vec<QuarantineRecord>,
    pub counts: Counts,
    pub redaction_kinds: BTreeSet<String>,
    evidence: Vec<String>,
    evidence_units: usize,
    evidence_truncated: bool,
    /// `messages` 안의 "현재" 메시지 인덱스(원본 `current` 객체 참조).
    current: Option<usize>,
}

impl ImportSink {
    const MAX_QUARANTINE_RECORDS: usize = 512;
    const MAX_EVIDENCE_LINES: usize = 100;
    const MAX_EVIDENCE_UNITS: usize = 8 * 1024;

    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
            quarantine: Vec::new(),
            counts: Counts::default(),
            redaction_kinds: BTreeSet::new(),
            evidence: Vec::new(),
            evidence_units: 0,
            evidence_truncated: false,
            current: None,
        }
    }

    /// 원본 `redact` 클로저/`ParseSink.redact`: 마스킹하고 카운트·종류를 적재한다.
    pub fn redact(&mut self, input: &str) -> String {
        let r = redact_imported_text(input);
        self.counts.redacted += r.redacted;
        self.redaction_kinds.extend(r.kinds);
        r.value
    }

    /// 원본 `quarantineRecord`: 상한까지만 기록하고 건수는 항상 센다.
    pub fn quarantine_record(&mut self, record: usize, raw: &str, reason: &'static str) {
        if self.quarantine.len() < Self::MAX_QUARANTINE_RECORDS {
            let sha256 = format!("{:x}", sha2::Sha256::digest(raw.as_bytes()));
            self.quarantine.push(QuarantineRecord { record, byte_length: raw.len(), sha256, reason });
        }
        self.counts.quarantined += 1;
    }

    /// 원본 `EvidenceCollector.add`/`ParseSink.addEvidence`(원본도 `line.length`=UTF-16 단위로 센다).
    pub fn add_evidence(&mut self, line: String) {
        if line.is_empty() {
            return;
        }
        let units = utf16_len(&line);
        if self.evidence.len() >= Self::MAX_EVIDENCE_LINES || self.evidence_units + units > Self::MAX_EVIDENCE_UNITS {
            self.evidence_truncated = true;
            return;
        }
        self.evidence_units += units;
        self.evidence.push(line);
    }

    /// 원본 `closeEvidence`: 모은 증거를 "현재" 메시지에 붙인다.
    pub fn close_evidence(&mut self) {
        if let Some(i) = self.current
            && !self.evidence.is_empty()
        {
            let m = &mut self.messages[i];
            m.tool_evidence.get_or_insert_with(Vec::new).append(&mut self.evidence);
        }
        self.evidence.clear();
        self.evidence_units = 0;
    }

    /// 원본 `pushMessage`: 보이는 텍스트를 대화에 조립한다(호출자가 `mapped`를 센다).
    pub fn push_message(&mut self, role: Role, raw_text: &str, timestamp: Option<&str>) {
        let sanitized = self.redact(raw_text).trim().to_string();
        if role == Role::User {
            self.close_evidence();
            if sanitized.is_empty() {
                self.current = None;
                return;
            }
            self.messages.push(ImportedMessage {
                role,
                text: sanitized,
                timestamp: timestamp.map(str::to_string),
                tool_evidence: None,
            });
            self.current = Some(self.messages.len() - 1);
            return;
        }
        if sanitized.is_empty() {
            return;
        }
        if let Some(i) = self.current.filter(|&i| self.messages[i].role == Role::Assistant) {
            let m = &mut self.messages[i];
            m.text = if m.text.is_empty() { sanitized } else { format!("{}\n\n{sanitized}", m.text) };
        } else {
            self.close_evidence();
            self.messages.push(ImportedMessage {
                role,
                text: sanitized,
                timestamp: timestamp.map(str::to_string),
                tool_evidence: None,
            });
            self.current = Some(self.messages.len() - 1);
        }
    }
}

#[cfg(test)]
mod tests;

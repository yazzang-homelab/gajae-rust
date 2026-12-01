//! 원본 `session-import/detect.ts`: 결정적 원본 형식 감지.
//! 읽은 바이트의 앞부분 표본으로 JSONL/JSON과 provider를 봉투 표지로 정한다. `--provider`는 후보를
//! 좁히고 다른 provider로 보이면 `format_mismatch`로 닫힌다. 어느 봉투에도 안 맞으면
//! 추측 파싱으로 넘어가지 않고 `unsupported_format`이다.

use serde_json::Value;

use super::types::{FormatId, ProviderId, SessionImportError};
use super::utf16_head;

/// 봉투 스니핑에 보는 앞쪽 바이트 수(원본 `DETECTION_SAMPLE_BYTES`; JS는 UTF-16 단위로 자른다).
const DETECTION_SAMPLE_UNITS: usize = 256 * 1024;

/// 원본 `SessionImportDetection`.
#[derive(Debug, Clone, Copy)]
pub struct Detection {
    pub provider: ProviderId,
    pub format: FormatId,
}

fn detect_jsonl(text: &str) -> Option<Detection> {
    let mut saw_codex = false;
    let mut saw_claude = false;
    let mut examined = 0usize;
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            // 앞쪽 깨진 줄은 감지를 결정하지 않는다; 어댑터가 보고한다.
            Err(_) if examined < 8 => continue,
            Err(_) => break,
        };
        if !value.is_object() {
            continue;
        }
        examined += 1;
        let ty = value.get("type").and_then(Value::as_str);
        if ty == Some("session_meta") && value.get("payload").is_some_and(Value::is_object) {
            return Some(Detection { provider: ProviderId::Codex, format: FormatId::CodexRolloutJsonl });
        }
        if matches!(ty, Some("response_item" | "turn_context" | "world_state")) {
            saw_codex = true;
        }
        if ty == Some("event_msg") {
            saw_codex = true;
        }
        if matches!(ty, Some("user" | "assistant" | "summary" | "system"))
            && (value.get("sessionId").is_some()
                || value.get("parentUuid").is_some()
                || value.get("leafUuid").is_some()
                || value.get("message").is_some_and(Value::is_object))
        {
            saw_claude = true;
        }
        if saw_codex && saw_claude {
            break;
        }
        if examined >= 32 {
            break;
        }
    }
    if saw_codex && !saw_claude {
        return Some(Detection { provider: ProviderId::Codex, format: FormatId::CodexRolloutJsonl });
    }
    if saw_claude && !saw_codex {
        return Some(Detection { provider: ProviderId::Claude, format: FormatId::ClaudeCodeJsonl });
    }
    None
}

fn looks_like_claude_export(value: &Value) -> bool {
    let conversations: &[Value] = match value {
        Value::Array(a) => a.as_slice(),
        other => std::slice::from_ref(other),
    };
    if conversations.is_empty() || !conversations.iter().all(Value::is_object) {
        return false;
    }
    conversations.iter().all(|conversation| {
        let Some(chat_messages) = conversation.get("chat_messages").and_then(Value::as_array) else { return false };
        // `uuid`+`chat_messages`가 claude.ai 내보내기 봉투다; sender 표지 없는
        // 벌거숭이 chat_messages 배열만으로는 부족하다.
        let senders = &chat_messages[..chat_messages.len().min(8)];
        conversation.get("uuid").is_some_and(Value::is_string)
            || senders
                .iter()
                .any(|m| matches!(m.get("sender").and_then(Value::as_str), Some("human" | "assistant")))
    })
}

/// 원본 `detectSessionImportFormat`: 명시 원본 파일의 provider/형식을 감지한다.
/// `text`는 이미 크기 제한을 통과한 전체 원본이다.
pub fn detect_session_import_format(text: &str, requested: Option<ProviderId>) -> Result<Detection, SessionImportError> {
    let sample = utf16_head(text, DETECTION_SAMPLE_UNITS);
    let mut detected: Option<Detection> = None;

    let trimmed = sample.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        // "JSON 문서"와 "JSONL" 사이에서 모호하다: 전체 텍스트가 표본일 때만 문서 파싱을
        // 시도한다(원본은 항상 전체 파싱을 시도하고 실패하면 JSONL로 넘긴다).
        if let Ok(document) = serde_json::from_str::<Value>(text)
            && looks_like_claude_export(&document)
        {
            detected = Some(Detection { provider: ProviderId::Claude, format: FormatId::ClaudeExportJson });
        }
        // 한 줄짜리 JSONL도 문서 파싱이 되므로, export가 아니면 JSONL 감지로 넘긴다.
    }
    if detected.is_none() {
        detected = detect_jsonl(&sample);
    }

    let Some(detected) = detected else {
        return Err(SessionImportError::new(
            "unsupported_format",
            "detect",
            "Could not detect a supported Codex or Claude transcript format. Pass --provider codex|claude to force a provider, or export the session again.",
        ));
    };
    if let Some(requested) = requested
        && detected.provider != requested
    {
        return Err(SessionImportError::new(
            "format_mismatch",
            "detect",
            format!(
                "The source looks like a {} transcript ({}) but --provider {} was requested.",
                detected.provider.as_str(),
                detected.format.as_str(),
                requested.as_str()
            ),
        ));
    }
    Ok(detected)
}

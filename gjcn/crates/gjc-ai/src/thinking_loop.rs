//! Gemini 추론 요약 머리말 폭주 감지기(원본 `packages/ai/src/utils/thinking-loop.ts`, #7926).
//!
//! Gemini 모델이 도구를 부르거나 답하지 않고 마크다운 제목(`## ...`)이나 전체 굵은 줄(`**Title**`)을
//! 끝없이 되풀이하며 토큰 예산을 소진하는 루프를 감지해 스트림을 중단한다.

use regex::Regex;
use std::sync::LazyLock;

/// 폭주 감지 시 `AssistantMessage.error_code`에 기록되는 종결 오류 코드(재시도 정책에서 terminal 분류).
pub const GEMINI_HEADER_RUNAWAY_ERROR_CODE: &str = "gemini_header_runaway";

/// 연속 추론 요약 머리말 임계치(원본 `GEMINI_HEADER_RUNAWAY_THRESHOLD`).
pub const GEMINI_HEADER_RUNAWAY_THRESHOLD: usize = 64;

/// 모델 ID가 Gemini 계열인지 판정한다(직접 Google API·프록시 공통).
pub fn is_gemini_model(model_id: &str) -> bool {
    model_id.to_ascii_lowercase().contains("gemini")
}

/// 다듬은 한 줄이 Gemini 추론 요약 머리말(ATX 제목 또는 전체 굵은/굵은기울임 줄)인지 판정한다.
pub fn is_reasoning_summary_header(line: &str) -> bool {
    static ATX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6}[ \t]+\S").expect("정규식"));
    static BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\*{2,3}.+\*{2,3}$").expect("정규식"));
    ATX.is_match(line) || BOLD.is_match(line)
}

/// 폭주 감지 시 고정 오류 문구.
pub fn runaway_error_message(count: usize) -> String {
    format!(
        "Gemini reasoning-summary header runaway detected at {count} consecutive headers. Interrupted to prevent budget exhaustion."
    )
}

/// 한 추론 블록 안에서 연속된 Gemini 요약 머리말 개수를 센다(원본 `GeminiHeaderRunDetector`).
/// 본문 문단 줄은 카운트를 초기화하지 않으며, 텍스트/도구 호출 전환 시 [`Self::reset`]을 부른다.
#[derive(Debug, Default)]
pub struct GeminiHeaderRunDetector {
    pending: String,
    count: usize,
    fired: bool,
}

impl GeminiHeaderRunDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// 사고 델타를 먹인다. 임계치에 처음 도달한 순간 딱 한 번 `true`를 돌려준다.
    pub fn push(&mut self, delta: &str) -> bool {
        if self.fired || delta.is_empty() {
            return false;
        }
        self.pending.push_str(delta);
        while let Some(nl) = self.pending.find('\n') {
            let line = self.pending[..nl].trim().to_string();
            self.pending.drain(..=nl);
            if !line.is_empty() && is_reasoning_summary_header(&line) {
                self.count += 1;
                if self.count >= GEMINI_HEADER_RUNAWAY_THRESHOLD {
                    self.fired = true;
                    return true;
                }
            }
        }
        false
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn fired(&self) -> bool {
        self.fired
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.count = 0;
        self.fired = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_matching_rules() {
        assert!(is_reasoning_summary_header("## Confirming Safety"));
        assert!(is_reasoning_summary_header("###### Deep Step"));
        assert!(is_reasoning_summary_header("**Verifying Completion**"));
        assert!(is_reasoning_summary_header("***Checking Output***"));
        assert!(!is_reasoning_summary_header("Inline **bold** inside prose."));
        assert!(!is_reasoning_summary_header("#NoSpace"));
        assert!(!is_reasoning_summary_header("####### SevenHashes"));
        assert!(is_gemini_model("google/gemini-3.5-flash"));
        assert!(is_gemini_model("Gemini-4-Carbon"));
        assert!(!is_gemini_model("claude-fable-5-2"));
    }

    #[test]
    fn detector_trips_once_at_64_and_resets() {
        let mut d = GeminiHeaderRunDetector::new();
        for i in 1..GEMINI_HEADER_RUNAWAY_THRESHOLD {
            assert!(!d.push(&format!("**Step {i}**\nParagraph text here.\n")));
        }
        assert_eq!(d.count(), 63);
        // Chunked across two deltas
        assert!(!d.push("**Step "));
        assert!(d.push("64**\n"));
        assert_eq!(d.count(), 64);
        // Latched: subsequent headers don't fire again
        assert!(!d.push("**Step 65**\n"));
        // Reset re-arms
        d.reset();
        assert_eq!(d.count(), 0);
        assert!(!d.fired());
        assert!(!d.push("## Fresh\n"));
        assert_eq!(d.count(), 1);
    }
}

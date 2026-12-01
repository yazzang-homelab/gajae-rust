//! 마지막 어시스턴트 메시지의 초당 출력 토큰(원본 `status-line/token-rate.ts`).

const MIN_DURATION_MS: f64 = 100.0;

/// 메시지 한 건(원본 `MaybeAssistantMessage`). 값이 없으면 `None`.
#[derive(Clone, Debug, Default)]
pub struct RateMessage {
    pub role: Option<String>,
    pub timestamp: Option<f64>,
    pub duration: Option<f64>,
    pub output: Option<f64>,
}

fn is_assistant(m: &RateMessage) -> bool {
    m.role.as_deref() == Some("assistant") && m.timestamp.is_some() && m.output.is_some()
}

/// 원본 `calculateTokensPerSecond`.
pub fn calculate_tokens_per_second(messages: &[RateMessage], is_streaming: bool, now_ms: f64) -> Option<f64> {
    let assistant = messages.iter().rev().find(|m| is_assistant(m))?;
    let output_tokens = assistant.output?;
    if !output_tokens.is_finite() || output_tokens <= 0.0 {
        return None;
    }
    let duration_ms = match assistant.duration {
        Some(d) if d.is_finite() && d > 0.0 => Some(d),
        _ if is_streaming => Some(now_ms - assistant.timestamp?),
        _ => None,
    }?;
    if duration_ms < MIN_DURATION_MS || duration_ms.is_nan() {
        return None;
    }
    let tps = (output_tokens * 1000.0) / duration_ms;
    if !tps.is_finite() || tps <= 0.0 { None } else { Some(tps) }
}

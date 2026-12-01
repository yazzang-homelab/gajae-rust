//! 상태줄 명령 세그먼트 옵션 정규화(원본 `status-line/command.ts`의 `normalizeStatusLineCommandOptions`).
//! 하위 프로세스 실행(`runStatusLineCommand`)은 화면 루프 층에서 붙인다.

use crate::js::js_trim;

const DEFAULT_TIMEOUT_MS: f64 = 500.0;
const MIN_TIMEOUT_MS: f64 = 50.0;
const MAX_TIMEOUT_MS: f64 = 10_000.0;
const DEFAULT_REFRESH_MS: f64 = 5_000.0;
const MIN_REFRESH_MS: f64 = 250.0;
const MAX_REFRESH_MS: f64 = 60_000.0;
pub const STATUS_LINE_COMMAND_DEFAULT_MAX_LENGTH: f64 = 80.0;
pub const STATUS_LINE_COMMAND_MAX_LENGTH: f64 = 256.0;

/// 설정에서 읽은 그대로의 값(숫자가 아니거나 없으면 `None`).
#[derive(Clone, Debug, Default)]
pub struct StatusLineCommandOptions {
    pub command: Option<String>,
    pub timeout_ms: Option<f64>,
    pub refresh_ms: Option<f64>,
    pub max_length: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedStatusLineCommandOptions {
    pub command: String,
    pub timeout_ms: f64,
    pub refresh_ms: f64,
    pub max_length: f64,
}

fn clamp_integer(value: Option<f64>, fallback: f64, min: f64, max: f64) -> f64 {
    let v = match value {
        Some(v) if v.is_finite() => v,
        _ => fallback,
    };
    max.min(v.trunc()).max(min)
}

pub fn normalize_status_line_command_options(value: Option<&StatusLineCommandOptions>) -> ResolvedStatusLineCommandOptions {
    let default = StatusLineCommandOptions::default();
    let r = value.unwrap_or(&default);
    ResolvedStatusLineCommandOptions {
        command: r.command.as_deref().map(|c| js_trim(c).to_string()).unwrap_or_default(),
        timeout_ms: clamp_integer(r.timeout_ms, DEFAULT_TIMEOUT_MS, MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
        refresh_ms: clamp_integer(r.refresh_ms, DEFAULT_REFRESH_MS, MIN_REFRESH_MS, MAX_REFRESH_MS),
        max_length: clamp_integer(r.max_length, STATUS_LINE_COMMAND_DEFAULT_MAX_LENGTH, 1.0, STATUS_LINE_COMMAND_MAX_LENGTH),
    }
}

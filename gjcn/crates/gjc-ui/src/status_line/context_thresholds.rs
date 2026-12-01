//! 컨텍스트 사용량 단계와 색(원본 `status-line/context-thresholds.ts`).

use crate::theme_keys::ThemeColor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextUsageLevel {
    Normal,
    Warning,
    Purple,
    Error,
}

impl ContextUsageLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Purple => "purple",
            Self::Error => "error",
        }
    }
}

const WARNING_PERCENT: f64 = 50.0;
const WARNING_TOKENS: f64 = 150_000.0;
const PURPLE_PERCENT: f64 = 70.0;
const PURPLE_TOKENS: f64 = 270_000.0;
const ERROR_PERCENT: f64 = 90.0;
const ERROR_TOKENS: f64 = 500_000.0;

fn reaches_threshold(percent: f64, window: f64, percent_threshold: f64, token_threshold: f64) -> bool {
    if !percent.is_finite() || percent <= 0.0 {
        return false;
    }
    if !window.is_finite() || window <= 0.0 {
        return percent >= percent_threshold;
    }
    let token_percent_threshold = (token_threshold / window) * 100.0;
    percent >= percent_threshold.min(token_percent_threshold)
}

pub fn get_context_usage_level(context_percent: f64, context_window: f64) -> ContextUsageLevel {
    if reaches_threshold(context_percent, context_window, ERROR_PERCENT, ERROR_TOKENS) {
        ContextUsageLevel::Error
    } else if reaches_threshold(context_percent, context_window, PURPLE_PERCENT, PURPLE_TOKENS) {
        ContextUsageLevel::Purple
    } else if reaches_threshold(context_percent, context_window, WARNING_PERCENT, WARNING_TOKENS) {
        ContextUsageLevel::Warning
    } else {
        ContextUsageLevel::Normal
    }
}

pub fn get_context_usage_theme_color(level: ContextUsageLevel) -> ThemeColor {
    match level {
        ContextUsageLevel::Error => ThemeColor::Error,
        ContextUsageLevel::Purple => ThemeColor::ThinkingHigh,
        ContextUsageLevel::Warning => ThemeColor::Warning,
        ContextUsageLevel::Normal => ThemeColor::StatusLineContext,
    }
}

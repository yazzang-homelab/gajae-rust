//! 상태줄 프리셋(원본 `status-line/presets.ts`).

use super::types::{GitOptions, ModelOptions, PathOptions, SegmentOptions, TimeOptions};

pub struct PresetDef {
    pub left_segments: &'static [&'static str],
    pub right_segments: &'static [&'static str],
    pub separator: &'static str,
    pub segment_options: SegmentOptions,
}

fn model(show_thinking_level: bool) -> Option<ModelOptions> {
    Some(ModelOptions { show_thinking_level: Some(show_thinking_level), show_context_percent: None })
}
fn path(abbreviate: bool, max_length: f64, strip: Option<bool>) -> Option<PathOptions> {
    Some(PathOptions { abbreviate: Some(abbreviate), max_length: Some(max_length), strip_work_prefix: strip })
}
fn git(b: bool, st: bool, un: bool, ut: bool) -> Option<GitOptions> {
    Some(GitOptions { show_branch: Some(b), show_staged: Some(st), show_unstaged: Some(un), show_untracked: Some(ut) })
}

/// 원본 `STATUS_LINE_PRESETS`의 이름 목록(정의 순서).
pub const PRESET_NAMES: [&str; 8] = ["default", "default-usage", "minimal", "compact", "full", "nerd", "ascii", "custom"];

/// 원본 `getPreset`: 모르는 이름은 `default`.
pub fn get_preset(name: &str) -> PresetDef {
    let all = |m: bool| SegmentOptions { model: model(m), path: path(true, 32.0, Some(true)), git: git(true, true, true, true), ..Default::default() };
    match name {
        "default-usage" => PresetDef {
            left_segments: &["model", "mode", "git", "pr", "path"],
            right_segments: &["session_name", "jobs", "token_rate", "usage", "cost"],
            separator: "slash",
            segment_options: all(true),
        },
        "minimal" => PresetDef {
            left_segments: &["path", "git"],
            right_segments: &["session_name", "jobs", "mode", "context_pct"],
            separator: "slash",
            segment_options: SegmentOptions { path: path(true, 30.0, None), git: git(true, false, false, false), ..Default::default() },
        },
        "compact" => PresetDef {
            left_segments: &["model", "mode", "git", "pr"],
            right_segments: &["session_name", "jobs", "cost"],
            separator: "slash",
            segment_options: SegmentOptions { model: model(false), git: git(true, true, true, false), ..Default::default() },
        },
        "full" => PresetDef {
            left_segments: &["gajae", "hostname", "model", "mode", "path", "git", "pr", "subagents"],
            right_segments: &["session_name", "jobs", "token_in", "token_out", "token_rate", "cache_read", "cost", "time_spent", "time"],
            separator: "powerline",
            segment_options: SegmentOptions {
                model: model(true),
                path: path(true, 50.0, None),
                git: git(true, true, true, true),
                time: Some(TimeOptions { format: Some("24h".into()), show_seconds: Some(false) }),
                ..Default::default()
            },
        },
        "nerd" => PresetDef {
            left_segments: &["gajae", "hostname", "model", "mode", "path", "git", "pr", "session", "subagents"],
            right_segments: &["session_name", "jobs", "token_in", "token_out", "cache_read", "cache_write", "token_rate", "cost", "context_total", "time_spent", "time"],
            separator: "powerline",
            segment_options: SegmentOptions {
                model: model(true),
                path: path(true, 60.0, None),
                git: git(true, true, true, true),
                time: Some(TimeOptions { format: Some("24h".into()), show_seconds: Some(true) }),
                ..Default::default()
            },
        },
        "ascii" => PresetDef {
            left_segments: &["model", "mode", "path", "git", "pr"],
            right_segments: &["session_name", "jobs", "token_total", "cost"],
            separator: "ascii",
            segment_options: SegmentOptions { model: model(true), path: path(true, 40.0, None), git: git(true, true, true, true), ..Default::default() },
        },
        "custom" => PresetDef {
            left_segments: &["model", "mode", "path", "git", "pr"],
            right_segments: &["session_name", "jobs", "token_total", "cost"],
            separator: "slash",
            segment_options: SegmentOptions::default(),
        },
        _ => PresetDef {
            left_segments: &["model", "mode", "git", "pr", "path"],
            right_segments: &["session_name", "jobs", "token_rate", "cost"],
            separator: "slash",
            segment_options: all(true),
        },
    }
}

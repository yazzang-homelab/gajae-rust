//! 상태줄 세그먼트 입력 타입(원본 `status-line/types.ts`).
//! 원본의 `session: AgentSession`은 세그먼트가 실제로 읽는 값만 담은 `SegmentSession`으로 바꾸고,
//! 프로세스 전역(`process.cwd()`·`os.homedir()`·`Date.now()`·`TERMINAL.hyperlinks` 등)은 `SegmentEnv`로 받는다.

use super::command::StatusLineCommandOptions;

#[derive(Clone, Debug, Default)]
pub struct ModelOptions {
    pub show_thinking_level: Option<bool>,
    pub show_context_percent: Option<bool>,
}
#[derive(Clone, Debug, Default)]
pub struct PathOptions {
    pub abbreviate: Option<bool>,
    pub max_length: Option<f64>,
    pub strip_work_prefix: Option<bool>,
}
#[derive(Clone, Debug, Default)]
pub struct GitOptions {
    pub show_branch: Option<bool>,
    pub show_staged: Option<bool>,
    pub show_unstaged: Option<bool>,
    pub show_untracked: Option<bool>,
}
#[derive(Clone, Debug, Default)]
pub struct TimeOptions {
    /// `"12h"`이면 12시간제, 그 밖에는 24시간제.
    pub format: Option<String>,
    pub show_seconds: Option<bool>,
}
#[derive(Clone, Debug, Default)]
pub struct UsageOptions {
    /// `"remaining"`이면 남은 비율, 그 밖에는 사용 비율.
    pub mode: Option<String>,
}

/// 원본 `StatusLineSegmentOptions`.
#[derive(Clone, Debug, Default)]
pub struct SegmentOptions {
    pub model: Option<ModelOptions>,
    pub path: Option<PathOptions>,
    pub git: Option<GitOptions>,
    pub time: Option<TimeOptions>,
    pub usage: Option<UsageOptions>,
    pub command: Option<StatusLineCommandOptions>,
}

/// 계획·목표 모드 표시 상태.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModeState {
    pub enabled: bool,
    pub paused: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UsageStats {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub premium_requests: f64,
    pub cost: f64,
    pub tokens_per_second: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct JobsSnapshot {
    pub active_monitor_count: f64,
    pub active_cron_count: f64,
    /// 접힌 작업 목록(각 항목은 `backgrounded` 여부). `None`이면 목록 없음.
    pub folded_jobs: Option<Vec<bool>>,
    /// `"none" | "running" | "failed"`.
    pub worst_state: String,
}

#[derive(Clone, Debug, Default)]
pub struct GitStatus {
    pub staged: f64,
    pub unstaged: f64,
    pub untracked: f64,
}

#[derive(Clone, Debug, Default)]
pub struct GitInfo {
    pub branch: Option<String>,
    pub status: Option<GitStatus>,
    pub pr: Option<(u64, String)>,
}

#[derive(Clone, Debug)]
pub struct UsageWindow {
    pub label: String,
    pub percent: f64,
    pub reset_value: Option<f64>,
    /// `'m'` 또는 `'h'`.
    pub reset_unit: Option<char>,
}

#[derive(Clone, Debug, Default)]
pub struct CommandState {
    pub output: Option<String>,
    pub failed: bool,
    pub pending: bool,
}

/// 모델 정보(세그먼트가 읽는 필드만).
#[derive(Clone, Debug, Default)]
pub struct ModelInfo {
    pub id: Option<String>,
    pub name: Option<String>,
    pub provider: String,
    pub api: String,
    pub base_url: String,
    /// `model.thinking`이 있는지(생각 설정 객체의 참/거짓).
    pub thinking: bool,
}

/// 진행 중인 목표(`getGoalModeState().goal`).
#[derive(Clone, Debug, Default)]
pub struct GoalState {
    pub status: Option<String>,
    pub tokens_used: f64,
}

/// 원본 `ctx.session`에서 세그먼트가 읽는 값.
#[derive(Clone, Debug, Default)]
pub struct SegmentSession {
    pub model: Option<ModelInfo>,
    pub thinking_level: Option<String>,
    pub unavailable_model_profile: Option<String>,
    pub fast_mode_active: bool,
    pub goal: Option<GoalState>,
    /// 설정 `goal.statusInFooter`가 `true`인지.
    pub goal_status_in_footer: bool,
    pub using_oauth: bool,
    pub session_id: Option<String>,
    pub session_name: Option<String>,
}

/// 프로세스 전역 값(원본은 직접 읽는다).
#[derive(Clone, Debug, Default)]
pub struct SegmentEnv {
    pub project_dir: String,
    pub home_dir: String,
    pub tmp_dir: String,
    pub hostname: String,
    pub hyperlinks: bool,
    pub now_ms: f64,
    /// 지역 시각(`Date#getHours/getMinutes/getSeconds`).
    pub local_hours: u32,
    pub local_minutes: u32,
    pub local_seconds: u32,
}

/// 원본 `SegmentContext`.
#[derive(Clone, Debug, Default)]
pub struct SegmentContext {
    pub session: SegmentSession,
    pub width: f64,
    pub options: SegmentOptions,
    pub plan_mode: Option<ModeState>,
    pub goal_mode: Option<ModeState>,
    pub usage_stats: UsageStats,
    pub context_percent: Option<f64>,
    pub context_window: f64,
    pub context_pct_segment_active: Option<bool>,
    pub auto_compact_enabled: bool,
    pub subagent_count: f64,
    pub jobs: JobsSnapshot,
    pub session_start_time: f64,
    pub git: GitInfo,
    pub usage: Option<Vec<UsageWindow>>,
    pub command: Option<CommandState>,
}

/// 원본 `RenderedSegment`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedSegment {
    pub content: String,
    pub visible: bool,
}

impl RenderedSegment {
    pub fn hidden() -> Self {
        Self { content: String::new(), visible: false }
    }
    pub fn shown(content: String) -> Self {
        Self { content, visible: true }
    }
}

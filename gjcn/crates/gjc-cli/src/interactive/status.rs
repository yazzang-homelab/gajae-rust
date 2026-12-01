//! 상태줄(원본 `modes/components/tool-status-header.ts`의 `StatusLineComponent`, 한 줄 배치 경로).
//! 세그먼트·프리셋·구분자·우선순위 줄은 `gjc-ui`의 `status_line`에 이미 있고, 여기서는 그 위의 합성(세그먼트 모으기 → 우선순위 탈락 →
//! 좌우 사이를 채우는 선)을 옮긴다.
//!
//! 이식하지 않은 것(이유): 여러 줄 배치(`statusLine.maxRows` 기본 1)·스킬 HUD·훅 상태·명령 세그먼트·사용량(OAuth 구독) 조회·`gh` PR 조회·
//! 미리보기 강조는 설정 화면 층이나 외부 호출이 필요해 아직 없다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{truncate_to_width, visible_width};
use gjc_ui::status_line::presets::get_preset;
use gjc_ui::status_line::priority_row::{PriorityItemSet, build_priority_row};
use gjc_ui::status_line::segments::render_segment;
use gjc_ui::status_line::separators::{SeparatorDef, SeparatorStyle, get_separator};
use gjc_ui::status_line::support::{get_session_accent_ansi, get_session_accent_hex};
use gjc_ui::status_line::types::{GitInfo, GitStatus, ModeState, SegmentContext, SegmentEnv, SegmentSession, UsageStats};
use gjc_ui::theme_keys::{ThemeBg, ThemeColor};
use gjc_ui::theme_state::theme;

/// 상태줄이 읽는 세션 값(원본 `AgentSession`에서 세그먼트가 읽는 것). 앱이 이벤트마다 갱신한다.
#[derive(Clone, Default)]
pub struct StatusData {
    pub session: SegmentSession,
    pub context_percent: Option<f64>,
    pub context_window: f64,
    pub usage_stats: UsageStats,
    pub plan_mode: Option<ModeState>,
    pub goal_mode: Option<ModeState>,
    pub auto_compact_enabled: bool,
    pub session_start_time: f64,
    pub git_branch: Option<String>,
    pub git_status: Option<GitStatus>,
    pub project_dir: String,
    pub home_dir: String,
    /// `JobsObserver.getSnapshot` 몫(`activity_indicator::job_feed`이 채운다).
    pub jobs: gjc_ui::status_line::types::JobsSnapshot,
    /// 도는 비-monitor 백그라운드 작업 수(원본 `tool-status-header.ts`의 `N job running`).
    pub running_background_jobs: usize,
    /// 도는 하위 에이전트 수(원본 `observerRegistry.getActiveSubagentCount`).
    pub subagent_count: f64,
}

pub struct StatusLine {
    pub data: Rc<RefCell<StatusData>>,
    version: String,
}

struct Collected {
    ctx: SegmentContext,
    separator: SeparatorDef,
    left: Vec<String>,
    left_ids: Vec<String>,
    right: Vec<String>,
    right_ids: Vec<Option<String>>,
}

impl StatusLine {
    pub fn new(data: Rc<RefCell<StatusData>>, version: &str) -> Self {
        Self { data, version: version.trim().to_string() }
    }

    fn env(&self, d: &StatusData) -> SegmentEnv {
        use chrono::Timelike;
        let now = chrono::Local::now();
        SegmentEnv {
            project_dir: d.project_dir.clone(),
            home_dir: d.home_dir.clone(),
            tmp_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            hostname: std::env::var("HOSTNAME").unwrap_or_default(),
            hyperlinks: false,
            now_ms: now.timestamp_millis() as f64,
            local_hours: now.hour(),
            local_minutes: now.minute(),
            local_seconds: now.second(),
        }
    }

    /// 원본 `#collectStatusSegments`: 기본 프리셋의 좌·우 세그먼트를 그리고 버전 표지를 오른쪽 끝에 붙인다.
    fn collect(&self, width: usize) -> Collected {
        let d = self.data.borrow();
        let th = theme();
        let preset = get_preset("default");
        // 원본 `#buildSegmentContext`: 그릴 때마다 사용량 백그라운드 조회를 시도한다(5분 간격).
        super::usage_live::refresh_in_background();
        let ctx = SegmentContext {
            session: super::usage_live::with_oauth(d.session.clone()),
            width: width as f64,
            options: preset.segment_options.clone(),
            plan_mode: d.plan_mode,
            goal_mode: d.goal_mode,
            usage_stats: d.usage_stats.clone(),
            context_percent: d.context_percent,
            context_window: d.context_window,
            context_pct_segment_active: Some(false),
            auto_compact_enabled: d.auto_compact_enabled,
            subagent_count: d.subagent_count,
            jobs: d.jobs.clone(),
            session_start_time: d.session_start_time,
            git: GitInfo { branch: d.git_branch.clone(), status: d.git_status.clone(), pr: None },
            usage: super::usage_live::segment(d.session.model.as_ref().map(|m| m.provider.as_str()), None),
            command: None,
        };
        let env = self.env(&d);
        let separator = get_separator(&SeparatorStyle::parse(preset.separator), &th);
        let mut left = Vec::new();
        let mut left_ids = Vec::new();
        for id in preset.left_segments {
            let r = render_segment(id, &th, &ctx, &env);
            if r.visible && !r.content.is_empty() {
                left.push(r.content);
                left_ids.push((*id).to_string());
            }
        }
        let mut right = Vec::new();
        let mut right_ids = Vec::new();
        for id in preset.right_segments {
            let r = render_segment(id, &th, &ctx, &env);
            if r.visible && !r.content.is_empty() {
                right.push(r.content);
                right_ids.push(Some((*id).to_string()));
            }
        }
        // 원본 `tool-status-header.ts`: 도는 비-monitor 백그라운드 작업 수(`N job[s] running`)가 버전 앞에 붙는다.
        if d.running_background_jobs > 0 {
            let icon = th.icon().agents;
            let label = format!("{} running", gjc_ui::tool_render::render_utils::format_count("job", d.running_background_jobs as f64));
            right.push(th.fg(ThemeColor::StatusLineSubagents, &if icon.is_empty() { label } else { format!("{icon} {label}") }));
            right_ids.push(None);
        }
        if !self.version.is_empty() {
            right.push(th.fg(ThemeColor::Dim, &format!("v{}", self.version)));
            right_ids.push(None);
        }
        Collected { ctx, separator, left, left_ids, right, right_ids }
    }
}

/// 원본 `#groupWidth`.
fn group_width(parts: &[String], cap_width: usize, sep_width: usize) -> usize {
    if parts.is_empty() {
        return 0;
    }
    let widths: usize = parts.iter().map(|p| visible_width(p)).sum();
    widths + (parts.len() - 1) * (sep_width + 2) + 2 + cap_width
}

/// 원본 `#renderStatusGroup`.
fn render_group(parts: &[String], left: bool, sep: &SeparatorDef, bg: &str, fg: &str, sep_ansi: &str) -> String {
    if parts.is_empty() {
        return String::new();
    }
    let s = if left { &sep.left } else { &sep.right };
    let cap = sep.end_caps.as_ref().map(|c| if left { &c.right } else { &c.left });
    let cap_prefix = match &sep.end_caps {
        Some(c) if c.use_bg_as_fg => bg.replace("\x1b[48;", "\x1b[38;"),
        _ => format!("{bg}{sep_ansi}"),
    };
    let cap_text = match cap {
        Some(c) if !c.is_empty() => format!("{cap_prefix}{c}\x1b[0m"),
        _ => String::new(),
    };
    let joiner = format!(" {sep_ansi}{s}{fg} ");
    let content = format!("{bg}{fg} {} \x1b[0m", parts.join(&joiner));
    if cap_text.is_empty() {
        content
    } else if left {
        content + &cap_text
    } else {
        cap_text + &content
    }
}

/// 원본 `#renderOverflowMarker`.
fn overflow_marker(count: usize, available: usize) -> String {
    if available == 0 || count == 0 {
        return String::new();
    }
    let with_count = format!("…+{count}");
    let text = if visible_width(&with_count) <= available { with_count } else { "…".to_string() };
    truncate_to_width(&theme().fg(ThemeColor::Dim, &text), available, Ellipsis::Unicode, false)
}

/// 원본 `#priorityItems`/`#priorityRanker`가 쓰는 우선순위 항목.
fn priority_items(c: &Collected) -> (PriorityItemSet, bool) {
    let collected = |id: &str| c.left_ids.iter().any(|x| x == id) || c.right_ids.iter().any(|x| x.as_deref() == Some(id));
    let inline_context_pct = c.ctx.options.model.as_ref().and_then(|m| m.show_context_percent) != Some(false) && c.ctx.context_pct_segment_active != Some(true);
    let goal_on = c.ctx.goal_mode.is_some_and(|g| g.enabled || g.paused);
    (
        PriorityItemSet {
            context: c.ctx.context_window > 0.0 && (collected("context_pct") || (collected("model") && inline_context_pct)),
            goal: collected("mode") && goal_on,
            model: collected("model"),
        },
        inline_context_pct,
    )
}

fn rank(c: &Collected, id: Option<&str>) -> u32 {
    let (include, inline) = priority_items(c);
    let any = include.context || include.goal;
    match id {
        Some("context_pct") if any => {
            if include.context {
                3
            } else {
                0
            }
        }
        Some("model") if any => {
            if include.context && inline {
                3
            } else if include.model {
                1
            } else {
                0
            }
        }
        Some("mode") if any && include.goal => 2,
        _ => 0,
    }
}

struct Placed {
    left: Vec<String>,
    right: Vec<String>,
    left_ids: Vec<String>,
    right_ids: Vec<Option<String>>,
    left_w: usize,
    right_w: usize,
    dropped: usize,
}

/// 원본 `layout(budget)`: 경로를 줄이는 단계(`#shrinkPathToWidth`)는 이식하지 않았다 — 경로 세그먼트는 이미 `maxLength` 안으로 줄어 있다.
fn layout(c: &Collected, budget: usize, left_cap: usize, right_cap: usize, left_sep: usize, right_sep: usize) -> Placed {
    let mut p = Placed { left: c.left.clone(), right: c.right.clone(), left_ids: c.left_ids.clone(), right_ids: c.right_ids.clone(), left_w: 0, right_w: 0, dropped: 0 };
    p.left_w = group_width(&p.left, left_cap, left_sep);
    p.right_w = group_width(&p.right, right_cap, right_sep);
    let total = |p: &Placed| p.left_w + p.right_w + usize::from(!p.left.is_empty() && !p.right.is_empty());
    while total(&p) > budget && (!p.left.is_empty() || !p.right.is_empty()) {
        let mut victim: Option<(bool, usize)> = None;
        let mut victim_rank = u32::MAX;
        for i in (0..p.right.len()).rev() {
            let r = rank(c, p.right_ids[i].as_deref());
            if r < victim_rank {
                victim_rank = r;
                victim = Some((true, i));
            }
        }
        for i in (0..p.left.len()).rev() {
            let r = rank(c, Some(p.left_ids[i].as_str()));
            if r < victim_rank {
                victim_rank = r;
                victim = Some((false, i));
            }
        }
        let Some((is_right, i)) = victim else { break };
        if is_right {
            p.right.remove(i);
            p.right_ids.remove(i);
            p.right_w = group_width(&p.right, right_cap, right_sep);
        } else {
            p.left.remove(i);
            p.left_ids.remove(i);
            p.left_w = group_width(&p.left, left_cap, left_sep);
        }
        p.dropped += 1;
    }
    p
}

impl Component for StatusLine {
    fn render(&mut self, width: usize) -> Vec<String> {
        let c = self.collect(width);
        if c.left.is_empty() && c.right.is_empty() {
            return Vec::new();
        }
        let th = theme();
        let bg = th.get_bg_ansi(ThemeBg::UserMessageBg).to_string();
        let fg = th.get_fg_ansi(ThemeColor::Text).to_string();
        let sep_ansi = th.get_fg_ansi(ThemeColor::StatusLineSep).to_string();
        let left_sep = visible_width(&c.separator.left);
        let right_sep = visible_width(&c.separator.right);
        let left_cap = c.separator.end_caps.as_ref().map_or(0, |e| visible_width(&e.right));
        let right_cap = c.separator.end_caps.as_ref().map_or(0, |e| visible_width(&e.left));
        let fill = width;

        let mut placed = layout(&c, fill, left_cap, right_cap, left_sep, right_sep);
        let mut reserved = 0;
        if placed.dropped > 0 && fill > 0 {
            for _ in 0..4 {
                let needed = fill.min(visible_width(&format!("…+{}", placed.dropped)));
                if needed <= reserved {
                    break;
                }
                reserved = needed;
                placed = layout(&c, fill.saturating_sub(reserved), left_cap, right_cap, left_sep, right_sep);
            }
        }
        let marker = overflow_marker(placed.dropped, reserved);
        // 우선순위 줄: 컨텍스트 %·목표·모델이 밀려났을 때만(원본 `#priorityRowFor`).
        let (include, inline) = priority_items(&c);
        if include.context || include.goal {
            let survived = |id: &str| placed.left_ids.iter().any(|x| x == id) || placed.right_ids.iter().any(|x| x.as_deref() == Some(id));
            let context_lost = include.context && !survived("context_pct") && !(inline && survived("model"));
            let goal_lost = include.goal && !survived("mode");
            let model_lost = include.model && !survived("model");
            if (context_lost || goal_lost || model_lost)
                && let Some(row) = build_priority_row(&th, &c.ctx, fill as f64, include)
            {
                return vec![truncate_to_width(&row, width, Ellipsis::Unicode, false)];
            }
        }
        let left_group = render_group(&placed.left, true, &c.separator, &bg, &fg, &sep_ansi);
        let right_group = render_group(&placed.right, false, &c.separator, &bg, &fg, &sep_ansi);
        let row = if left_group.is_empty() && right_group.is_empty() {
            marker
        } else if fill == 0 || placed.left.is_empty() || placed.right.is_empty() {
            let mid = if !left_group.is_empty() && !right_group.is_empty() { " " } else { "" };
            format!("{left_group}{mid}{right_group}{marker}")
        } else {
            let gap = (fill as isize - placed.left_w as isize - placed.right_w as isize - visible_width(&marker) as isize).max(1) as usize;
            let session_name = self.data.borrow().session.session_name.clone();
            let gap_color = session_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .and_then(|n| get_session_accent_ansi(&get_session_accent_hex(n)))
                .unwrap_or_else(|| th.get_fg_ansi(ThemeColor::Border).to_string());
            let horizontal = th.box_round().horizontal;
            format!("{left_group}{gap_color}{}\x1b[39m{right_group}{marker}", horizontal.repeat(gap))
        };
        let row = truncate_to_width(&row, width, Ellipsis::Unicode, false);
        if row.is_empty() { Vec::new() } else { vec![row] }
    }

    fn name(&self) -> &'static str {
        "StatusLine"
    }
}

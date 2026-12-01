//! 상태줄 세그먼트(원본 `status-line/segments.ts`).
//! 원본은 전역 `theme`를 읽지만 여기서는 `&Theme`를 인자로 받는다. 세그먼트가 던지는 오류는 `Err(())`로 두고
//! `render_segment`가 원본과 같이 `dim "?"`로 바꾼다.

use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;

use super::command::normalize_status_line_command_options;
use super::context_thresholds::{get_context_usage_level, get_context_usage_theme_color};
use super::model_name::shorten_model_id;
use super::support::{get_mini_max_thinking_mode, get_session_accent_ansi, get_session_accent_hex, path_is_within, path_join, relative_path_within_root, shorten_path, thinking_level_label};
use super::types::{ModeState, RenderedSegment, SegmentContext, SegmentEnv};
use crate::js::{format_duration, format_number, js_num_to_string, js_round, js_to_fixed, sanitize_status_text};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

type SegResult = Result<RenderedSegment, ()>;

fn with_icon(icon: &str, text: &str) -> String {
    if icon.is_empty() { text.to_string() } else { format!("{icon} {text}") }
}

/// JS의 `a || b`(문자열).
fn or<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.is_empty() { b } else { a }
}

fn truthy(n: f64) -> bool {
    n != 0.0 && !n.is_nan()
}

fn display_roots(env: &SegmentEnv) -> Vec<String> {
    vec!["/work".to_string(), path_join(&env.home_dir, "Projects")]
}

fn scratch_roots(env: &SegmentEnv) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    let mut add = |r: String| {
        if !roots.contains(&r) {
            roots.push(r);
        }
    };
    add(env.tmp_dir.clone());
    add(path_join(&env.home_dir, "tmp"));
    add("/tmp".into());
    add("/var/tmp".into());
    if cfg!(target_os = "macos") {
        add("/private/tmp".into());
        add("/private/var/tmp".into());
    }
    roots
}

fn strip_display_root(pwd: &str, env: &SegmentEnv) -> String {
    for root in display_roots(env) {
        if let Some(rel) = relative_path_within_root(&root, pwd) {
            return rel;
        }
    }
    pwd.to_string()
}

fn classify_project_dir(pwd: &str, env: &SegmentEnv) -> (bool, Option<String>) {
    for root in display_roots(env) {
        if path_is_within(&root, pwd) {
            return (false, None);
        }
    }
    for root in scratch_roots(env) {
        if path_is_within(&root, pwd) {
            return (true, relative_path_within_root(&root, pwd));
        }
    }
    (false, None)
}

fn normalize_premium_requests(value: f64) -> f64 {
    js_round((value + f64::EPSILON) * 100.0) / 100.0
}

/// UTF-16 단위 수(`String.prototype.length`).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn gajae(theme: &Theme) -> SegResult {
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::Accent, "🦞")))
}

fn model(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let state_model = ctx.session.model.as_ref();
    let opts = ctx.options.model.clone().unwrap_or_default();
    let model_id = state_model.and_then(|m| m.id.as_deref().or(m.name.as_deref()));
    let model_name = shorten_model_id(model_id);
    let icons = theme.icon();
    let mut content = with_icon(icons.model, &model_name);
    if let Some(p) = ctx.session.unavailable_model_profile.as_deref().filter(|p| !p.is_empty()) {
        content = format!("{} {content}", theme.fg(ThemeColor::Warning, &format!("profile unavailable: {}", sanitize_status_text(p))));
    }
    if ctx.session.fast_mode_active && !icons.fast.is_empty() {
        content.push_str(&format!(" {}", icons.fast));
    }
    let show_thinking = opts.show_thinking_level != Some(false);
    let mini_max = state_model.and_then(get_mini_max_thinking_mode);
    let level = ctx.session.thinking_level.as_deref().unwrap_or("off");
    let dot = theme.sep().dot;
    if show_thinking && mini_max.is_some() {
        let label = thinking_level_label(level, state_model).ok_or(())?;
        content.push_str(&format!("{dot}{label}"));
    } else if show_thinking && state_model.is_some_and(|m| m.thinking) && level != "off" {
        let th = theme.thinking();
        let text = match level {
            "minimal" => th.minimal,
            "low" => th.low,
            "medium" => th.medium,
            "high" => th.high,
            "xhigh" => th.xhigh,
            "max" => th.max,
            _ => "",
        };
        if !text.is_empty() {
            content.push_str(&format!("{dot}{text}"));
        }
    }
    if opts.show_context_percent != Some(false) && ctx.context_pct_segment_active != Some(true) {
        let window = ctx.context_window;
        if window > 0.0 {
            match ctx.context_percent.filter(|p| p.is_finite()) {
                Some(pct) => {
                    let color = get_context_usage_theme_color(get_context_usage_level(pct, window));
                    content.push_str(&format!("{dot}{}", theme.fg(color, &format!("{}%", js_to_fixed(pct, 1)))));
                }
                None => content.push_str(&format!("{dot}{}", theme.fg(ThemeColor::StatusLineContext, "?"))),
            }
        }
    }
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineModel, &content)))
}

/// 목표 표시의 아이콘과 색. 목표 모드가 아니면 `None`. 좁은 폭 우선순위 줄과 공유한다.
pub fn goal_status_display(theme: &Theme, ctx: &SegmentContext) -> Option<(String, ThemeColor)> {
    let mode = ctx.goal_mode?;
    if !mode.enabled && !mode.paused {
        return None;
    }
    let status = ctx.session.goal.as_ref().and_then(|g| g.status.as_deref()).unwrap_or(if mode.paused { "paused" } else { "active" });
    let icons = theme.icon();
    Some(match status {
        "paused" => (or(icons.pause, theme.symbol("status.pending")).to_string(), ThemeColor::Warning),
        "complete" => (theme.symbol("status.success").to_string(), ThemeColor::Success),
        "dropped" => (theme.symbol("status.aborted").to_string(), ThemeColor::Dim),
        _ => (icons.goal.to_string(), ThemeColor::Accent),
    })
}

fn render_goal_mode(theme: &Theme, ctx: &SegmentContext, mode: ModeState) -> RenderedSegment {
    let (icon, color) = goal_status_display(theme, ctx).unwrap_or_else(|| (theme.icon().goal.to_string(), ThemeColor::Accent));
    let mut parts = vec![with_icon(&icon, "Goal")];
    if ctx.session.goal_status_in_footer
        && let Some(goal) = &ctx.session.goal
    {
        parts.push(format_number(goal.tokens_used));
    }
    RenderedSegment { content: theme.fg(color, &parts.join(" ")), visible: mode.enabled || mode.paused }
}

fn mode(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let icons = theme.icon();
    let pause_suffix = if icons.pause.is_empty() { " (paused)".to_string() } else { format!(" {}", icons.pause) };
    if let Some(plan) = ctx.plan_mode.filter(|p| p.enabled || p.paused) {
        let label = if plan.paused { format!("Plan{pause_suffix}") } else { "Plan".to_string() };
        let content = with_icon(icons.plan, &label);
        let color = if plan.paused { ThemeColor::Warning } else { ThemeColor::Accent };
        return Ok(RenderedSegment::shown(theme.fg(color, &content)));
    }
    if let Some(goal) = ctx.goal_mode.filter(|g| g.enabled || g.paused) {
        return Ok(render_goal_mode(theme, ctx, goal));
    }
    Ok(RenderedSegment::hidden())
}

fn path_segment(theme: &Theme, ctx: &SegmentContext, env: &SegmentEnv) -> SegResult {
    let opts = ctx.options.path.clone().unwrap_or_default();
    let project_dir = env.project_dir.as_str();
    let (scratch, relative) = classify_project_dir(project_dir, env);
    let mut pwd = project_dir.to_string();
    if opts.strip_work_prefix != Some(false) {
        if scratch {
            if let Some(r) = relative.filter(|r| !r.is_empty()) {
                pwd = r;
            }
        } else {
            pwd = strip_display_root(&pwd, env);
        }
    }
    if opts.abbreviate != Some(false) {
        pwd = shorten_path(&pwd, &env.home_dir);
    }
    let max_len = opts.max_length.unwrap_or(40.0);
    if (js_len(&pwd) as f64) > max_len {
        let slice_len = (max_len - 1.0).max(0.0).trunc();
        let units: Vec<u16> = pwd.encode_utf16().collect();
        let tail: Vec<u16> = if slice_len == 0.0 || slice_len >= units.len() as f64 { units } else { units[units.len() - slice_len as usize..].to_vec() };
        pwd = format!("…{}", String::from_utf16_lossy(&tail));
    }
    let show_scratch_icon = scratch && opts.strip_work_prefix != Some(false);
    let icons = theme.icon();
    let icon = if show_scratch_icon { icons.scratch_folder } else { icons.folder };
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLinePath, &with_icon(icon, &pwd))))
}

fn git_segment(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let branch = ctx.git.branch.as_deref().filter(|b| !b.is_empty());
    let status = ctx.git.status.as_ref();
    if branch.is_none() && status.is_none() {
        return Ok(RenderedSegment::hidden());
    }
    let opts = ctx.options.git.clone().unwrap_or_default();
    let is_dirty = status.is_some_and(|s| s.staged > 0.0 || s.unstaged > 0.0 || s.untracked > 0.0);
    let show_branch = opts.show_branch != Some(false);
    let icons = theme.icon();
    let mut content = String::new();
    if show_branch
        && let Some(b) = branch
    {
        content = with_icon(icons.branch, b);
    }
    if let Some(s) = status {
        let mut ind: Vec<String> = Vec::new();
        if opts.show_unstaged != Some(false) && s.unstaged > 0.0 {
            ind.push(theme.fg(ThemeColor::StatusLineDirty, &format!("*{}", js_num_to_string(s.unstaged))));
        }
        if opts.show_staged != Some(false) && s.staged > 0.0 {
            ind.push(theme.fg(ThemeColor::StatusLineStaged, &format!("+{}", js_num_to_string(s.staged))));
        }
        if opts.show_untracked != Some(false) && s.untracked > 0.0 {
            ind.push(theme.fg(ThemeColor::StatusLineUntracked, &format!("?{}", js_num_to_string(s.untracked))));
        }
        if !ind.is_empty() {
            let text = ind.join(" ");
            if content.is_empty() && !show_branch {
                content = with_icon(icons.git, &text);
            } else if content.is_empty() {
                content = text;
            } else {
                content.push_str(&format!(" {text}"));
            }
        }
    }
    if content.is_empty() {
        return Ok(RenderedSegment::hidden());
    }
    let color = if is_dirty { ThemeColor::StatusLineGitDirty } else { ThemeColor::StatusLineGitClean };
    Ok(RenderedSegment::shown(theme.fg(color, &content)))
}

fn pr(theme: &Theme, ctx: &SegmentContext, env: &SegmentEnv) -> SegResult {
    let Some((number, url)) = &ctx.git.pr else { return Ok(RenderedSegment::hidden()) };
    let label = with_icon(theme.icon().pr, &format!("#{number}"));
    let content = if env.hyperlinks { format!("\x1b]8;;{url}\x07{label}\x1b]8;;\x07") } else { label };
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::Accent, &content)))
}

fn subagents(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    if ctx.subagent_count == 0.0 {
        return Ok(RenderedSegment::hidden());
    }
    let content = with_icon(theme.icon().agents, &js_num_to_string(ctx.subagent_count));
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineSubagents, &content)))
}

fn jobs(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let j = &ctx.jobs;
    let folded = j.folded_jobs.as_ref().map(|v| v.iter().filter(|b| **b).count()).unwrap_or(0);
    let visible = j.active_monitor_count > 0.0 || j.active_cron_count > 0.0 || folded > 0 || j.worst_state == "failed";
    if !visible {
        return Ok(RenderedSegment::hidden());
    }
    let icons = theme.icon();
    let mut parts: Vec<String> = Vec::new();
    if j.active_monitor_count > 0.0 {
        parts.push(with_icon(icons.agents, &js_num_to_string(j.active_monitor_count)));
    }
    if j.active_cron_count > 0.0 {
        parts.push(with_icon(icons.time, &js_num_to_string(j.active_cron_count)));
    }
    if folded > 0 {
        parts.push(with_icon(or(icons.pause, icons.agents), &format!("{folded} folded")));
    }
    if parts.is_empty() {
        parts.push(with_icon(icons.warning, "jobs"));
    }
    let color = if j.worst_state == "failed" { ThemeColor::Error } else { ThemeColor::StatusLineSubagents };
    Ok(RenderedSegment::shown(theme.fg(color, &parts.join(" "))))
}

fn token_in(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let input = ctx.usage_stats.input;
    if !truthy(input) {
        return Ok(RenderedSegment::hidden());
    }
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineSpend, &with_icon(theme.icon().input, &format_number(input)))))
}

fn token_out(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let output = ctx.usage_stats.output;
    if !truthy(output) {
        return Ok(RenderedSegment::hidden());
    }
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineOutput, &with_icon(theme.icon().output, &format_number(output)))))
}

fn token_total(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    // cacheRead는 매 턴 전체 캐시 컨텍스트를 다시 읽으므로 누적하면 N×컨텍스트가 된다. 빼는 것이 원본 의도다.
    let u = &ctx.usage_stats;
    let total = u.input + u.output + u.cache_write;
    if !truthy(total) {
        return Ok(RenderedSegment::hidden());
    }
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineSpend, &with_icon(theme.icon().tokens, &format_number(total)))))
}

fn token_rate(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let Some(tps) = ctx.usage_stats.tokens_per_second.filter(|t| truthy(*t)) else { return Ok(RenderedSegment::hidden()) };
    let content = with_icon(theme.icon().output, &format!("{}/s", js_to_fixed(tps, 1)));
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineOutput, &content)))
}

fn cost(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let u = &ctx.usage_stats;
    let premium = normalize_premium_requests(u.premium_requests);
    let using_subscription = ctx.session.model.is_some() && ctx.session.using_oauth;
    if !truthy(u.cost) && !using_subscription && !truthy(premium) {
        return Ok(RenderedSegment::hidden());
    }
    let mut parts: Vec<String> = Vec::new();
    if truthy(u.cost) {
        parts.push(format!("${}", js_to_fixed(u.cost, 2)));
    }
    if truthy(premium) {
        parts.push(format!("★ {}", format_number(premium)));
    }
    if using_subscription {
        parts.push("(sub)".into());
    }
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineCost, &parts.join(" "))))
}

fn context_pct(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let window = ctx.context_window;
    let known = ctx.context_percent.filter(|p| p.is_finite());
    let icons = theme.icon();
    let auto_icon = if ctx.auto_compact_enabled && !icons.auto.is_empty() { format!(" {}", icons.auto) } else { String::new() };
    let pct_text = match known {
        Some(p) => format!("{}%", js_to_fixed(p, 1)),
        None => "?".into(),
    };
    let text = format!("{pct_text}/{}{auto_icon}", format_number(window));
    let color = match known {
        None => ThemeColor::StatusLineContext,
        Some(p) => get_context_usage_theme_color(get_context_usage_level(p, window)),
    };
    Ok(RenderedSegment::shown(with_icon(icons.context, &theme.fg(color, &text))))
}

fn context_total(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let window = ctx.context_window;
    if !truthy(window) {
        return Ok(RenderedSegment::hidden());
    }
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineContext, &with_icon(theme.icon().context, &format_number(window)))))
}

fn time_spent(theme: &Theme, ctx: &SegmentContext, env: &SegmentEnv) -> SegResult {
    let elapsed = env.now_ms - ctx.session_start_time;
    if elapsed < 1000.0 {
        return Ok(RenderedSegment::hidden());
    }
    Ok(RenderedSegment::shown(with_icon(theme.icon().time, &format_duration(elapsed))))
}

fn time(theme: &Theme, ctx: &SegmentContext, env: &SegmentEnv) -> SegResult {
    let opts = ctx.options.time.clone().unwrap_or_default();
    let mut hours = env.local_hours;
    let mut suffix = "";
    if opts.format.as_deref() == Some("12h") {
        suffix = if hours >= 12 { "pm" } else { "am" };
        hours %= 12;
        if hours == 0 {
            hours = 12;
        }
    }
    let mut s = format!("{hours}:{:02}", env.local_minutes);
    if opts.show_seconds == Some(true) {
        s.push_str(&format!(":{:02}", env.local_seconds));
    }
    s.push_str(suffix);
    Ok(RenderedSegment::shown(with_icon(theme.icon().time, &s)))
}

fn session(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let id = ctx.session.session_id.as_deref().unwrap_or("");
    let units: Vec<u16> = id.encode_utf16().take(8).collect();
    let head = String::from_utf16_lossy(&units);
    let display = if head.is_empty() { "new".to_string() } else { head };
    Ok(RenderedSegment::shown(with_icon(theme.icon().session, &display)))
}

fn hostname(theme: &Theme, env: &SegmentEnv) -> SegResult {
    let name = env.hostname.split('.').next().unwrap_or("");
    Ok(RenderedSegment::shown(with_icon(theme.icon().host, name)))
}

fn cache_read(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let v = ctx.usage_stats.cache_read;
    if !truthy(v) {
        return Ok(RenderedSegment::hidden());
    }
    let icons = theme.icon();
    let parts: Vec<String> = [icons.cache.to_string(), icons.output.to_string(), format_number(v)].into_iter().filter(|p| !p.is_empty()).collect();
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineSpend, &parts.join(" "))))
}

fn cache_write(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let v = ctx.usage_stats.cache_write;
    if !truthy(v) {
        return Ok(RenderedSegment::hidden());
    }
    let icons = theme.icon();
    let parts: Vec<String> = [icons.cache.to_string(), icons.input.to_string(), format_number(v)].into_iter().filter(|p| !p.is_empty()).collect();
    Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineOutput, &parts.join(" "))))
}

fn command(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let Some(state) = &ctx.command else { return Ok(RenderedSegment::shown(theme.fg(ThemeColor::Dim, "?"))) };
    if let Some(output) = &state.output {
        let max = normalize_status_line_command_options(ctx.options.command.as_ref()).max_length;
        let text = truncate_to_width(&sanitize_status_text(output), max as usize, Ellipsis::Unicode, false);
        if !text.is_empty() {
            return Ok(RenderedSegment::shown(theme.fg(ThemeColor::StatusLineOutput, &text)));
        }
    }
    if state.failed {
        return Ok(RenderedSegment::shown(theme.fg(ThemeColor::Dim, "?")));
    }
    if state.pending {
        return Ok(RenderedSegment::shown(theme.fg(ThemeColor::Dim, "…")));
    }
    Ok(RenderedSegment::hidden())
}

fn session_name(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let Some(name) = ctx.session.session_name.as_deref().filter(|n| !n.is_empty()) else { return Ok(RenderedSegment::hidden()) };
    let ansi = get_session_accent_ansi(&get_session_accent_hex(name)).unwrap_or_else(|| theme.get_fg_ansi(ThemeColor::Accent).to_string());
    Ok(RenderedSegment::shown(format!("{ansi}{}\x1b[39m", sanitize_status_text(name))))
}

fn pick_usage_color(percent: f64, remaining: bool) -> ThemeColor {
    if remaining {
        if percent <= 20.0 {
            return ThemeColor::Error;
        }
        if percent <= 50.0 {
            return ThemeColor::Warning;
        }
        return ThemeColor::Muted;
    }
    if percent >= 80.0 {
        ThemeColor::Error
    } else if percent >= 50.0 {
        ThemeColor::Warning
    } else {
        ThemeColor::Muted
    }
}

fn format_usage_reset(value: f64, unit: char) -> String {
    let n = js_num_to_string;
    if unit == 'm' {
        if value < 60.0 {
            return format!("{}m", n(value));
        }
        let hours = (value / 60.0).floor();
        let mins = value % 60.0;
        return if mins > 0.0 { format!("{}h {}m", n(hours), n(mins)) } else { format!("{}h", n(hours)) };
    }
    if value < 24.0 {
        return format!("{}h", n(value));
    }
    let days = (value / 24.0).floor();
    let hours = value % 24.0;
    if hours > 0.0 { format!("{}d {}h", n(days), n(hours)) } else { format!("{}d", n(days)) }
}

fn usage(theme: &Theme, ctx: &SegmentContext) -> SegResult {
    let Some(windows) = ctx.usage.as_ref().filter(|w| !w.is_empty()) else { return Ok(RenderedSegment::hidden()) };
    let remaining = ctx.options.usage.as_ref().and_then(|u| u.mode.as_deref()) == Some("remaining");
    let parts: Vec<String> = windows
        .iter()
        .map(|w| {
            let display = if remaining { 0f64.max(100f64.min(100.0 - w.percent)) } else { w.percent };
            let pct_text = theme.fg(pick_usage_color(display, remaining), &format!("{}%", js_num_to_string(js_round(display))));
            let reset = match (w.reset_value, w.reset_unit) {
                (Some(v), Some(u)) => theme.fg(ThemeColor::Muted, &format!(" ({})", format_usage_reset(v, u))),
                _ => String::new(),
            };
            format!("{} {pct_text}{reset}", w.label)
        })
        .collect();
    Ok(RenderedSegment::shown(with_icon(theme.icon().time, &parts.join(theme.sep().dot))))
}

/// 세그먼트 이름 목록(원본 `SEGMENTS` 정의 순서 = `ALL_SEGMENT_IDS`).
pub const ALL_SEGMENT_IDS: [&str; 25] = [
    "gajae", "pi", "model", "mode", "path", "git", "pr", "subagents", "jobs", "token_in", "token_out", "token_total", "token_rate", "cost", "context_pct", "context_total", "time_spent", "time", "session", "hostname",
    "cache_read", "cache_write", "command", "session_name", "usage",
];

fn render_known(id: &str, theme: &Theme, ctx: &SegmentContext, env: &SegmentEnv) -> Option<SegResult> {
    Some(match id {
        "gajae" | "pi" => gajae(theme),
        "model" => model(theme, ctx),
        "mode" => mode(theme, ctx),
        "path" => path_segment(theme, ctx, env),
        "git" => git_segment(theme, ctx),
        "pr" => pr(theme, ctx, env),
        "subagents" => subagents(theme, ctx),
        "jobs" => jobs(theme, ctx),
        "token_in" => token_in(theme, ctx),
        "token_out" => token_out(theme, ctx),
        "token_total" => token_total(theme, ctx),
        "token_rate" => token_rate(theme, ctx),
        "cost" => cost(theme, ctx),
        "context_pct" => context_pct(theme, ctx),
        "context_total" => context_total(theme, ctx),
        "time_spent" => time_spent(theme, ctx, env),
        "time" => time(theme, ctx, env),
        "session" => session(theme, ctx),
        "hostname" => hostname(theme, env),
        "cache_read" => cache_read(theme, ctx),
        "cache_write" => cache_write(theme, ctx),
        "command" => command(theme, ctx),
        "session_name" => session_name(theme, ctx),
        "usage" => usage(theme, ctx),
        _ => return None,
    })
}

/// 원본 `renderSegment`: 모르는 id는 경고 표시, 세그먼트가 던지면 `dim "?"`.
pub fn render_segment(id: &str, theme: &Theme, ctx: &SegmentContext, env: &SegmentEnv) -> RenderedSegment {
    match render_known(id, theme, ctx, env) {
        None => {
            let label = truncate_to_width(&sanitize_status_text(id), 20, Ellipsis::Unicode, false);
            RenderedSegment::shown(theme.fg(ThemeColor::Warning, &format!("?unknown:{}", or(&label, "segment"))))
        }
        Some(Ok(r)) => r,
        Some(Err(())) => RenderedSegment::shown(theme.fg(ThemeColor::Dim, "?")),
    }
}

//! 도구 렌더러 공용 도구(원본 `tools/render-utils.ts`).
//! 설정(`settings`)을 읽는 `resolveImageOptions`와 `Hasher` 캐시 키는 이식하지 않았다(호출자가 값을 넘기고, 캐시는 출력이 같은 성능 장치).

use std::sync::OnceLock;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};
use regex::Regex;

use crate::js::{js_num_to_string, js_to_fixed, js_trim, js_trim_start};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

pub use crate::js::{format_duration, format_number};

// ── 표시 상수 ──

pub const PREVIEW_COLLAPSED_LINES: usize = 3;
pub const PREVIEW_EXPANDED_LINES: usize = 12;
pub const PREVIEW_COLLAPSED_ITEMS: usize = 8;
pub const PREVIEW_OUTPUT_COLLAPSED: usize = 3;
pub const PREVIEW_OUTPUT_EXPANDED: usize = 10;
pub const PREVIEW_DIFF_COLLAPSED_HUNKS: usize = 8;
pub const PREVIEW_DIFF_COLLAPSED_LINES: usize = 40;

pub const TRUNCATE_TITLE: usize = 60;
pub const TRUNCATE_CONTENT: usize = 80;
pub const TRUNCATE_LONG: usize = 100;
pub const TRUNCATE_LINE: usize = 110;
pub const TRUNCATE_SHORT: usize = 40;

pub const EXPAND_HINT: &str = "(Ctrl+O for more)";

/// 원본 `truncate`(utils/format.ts:85): UTF-16 길이 기준. 짝을 이룬 문자(서러게이트 쌍)는 쪼개지 않는다(원본은 쪼개져 깨진 글자가 남는다).
pub fn truncate(s: &str, max_len: usize, ellipsis: &str) -> String {
    let len16 = s.encode_utf16().count();
    if len16 <= max_len {
        return s.to_string();
    }
    let slice_len = max_len.saturating_sub(ellipsis.encode_utf16().count());
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if used + w > slice_len {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

/// 원본 `formatTitle`(기본은 굵게).
pub fn format_title(label: &str, theme: &Theme) -> String {
    theme.fg(ThemeColor::ToolTitle, &theme.bold(label))
}

/// 원본 `ToolUIStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolUiStatus {
    Success,
    Error,
    Warning,
    Info,
    Pending,
    Running,
    Aborted,
}

impl ToolUiStatus {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "success" => Self::Success,
            "error" => Self::Error,
            "warning" => Self::Warning,
            "info" => Self::Info,
            "pending" => Self::Pending,
            "running" => Self::Running,
            "aborted" => Self::Aborted,
            _ => return None,
        })
    }
}

/// 원본 `getPreviewLines`.
pub fn get_preview_lines(text: &str, max_lines: usize, max_line_len: usize, ellipsis: Ellipsis) -> Vec<String> {
    text.split('\n').filter(|l| !js_trim(l).is_empty()).take(max_lines).map(|l| truncate_to_width(js_trim(l), max_line_len, ellipsis, false)).collect()
}

/// 원본 `getDomain`: 호스트(앞 `www.` 제거). 파싱에 실패하면 입력 그대로.
pub fn get_domain(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => match u.host_str() {
            Some(h) => h.strip_prefix("www.").unwrap_or(h).to_string(),
            None => String::new(),
        },
        Err(_) => url.to_string(),
    }
}

// ── 서식(원본 `@gajae-code/utils` format.ts) ──

/// 원본 `pluralize`.
pub fn pluralize(label: &str, count: f64) -> String {
    if count == 1.0 {
        return label.to_string();
    }
    let lower = label.to_lowercase();
    if ["ch", "sh", "s", "x", "z"].iter().any(|s| lower.ends_with(s)) {
        return format!("{label}es");
    }
    let mut chars = lower.chars().rev();
    if chars.next() == Some('y') && chars.next().is_some_and(|c| !"aeiou".contains(c)) {
        return format!("{}ies", &label[..label.len() - 1]);
    }
    format!("{label}s")
}

/// 원본 `formatCount`.
pub fn format_count(label: &str, count: f64) -> String {
    let safe = if count.is_finite() { count } else { 0.0 };
    format!("{} {}", js_num_to_string(safe), pluralize(label, safe))
}

fn format_byte_unit(bytes: f64, unit: f64, clamp: bool) -> String {
    let tenths = crate::js::js_round(bytes / unit * 10.0);
    let tenths = if clamp { tenths.min(1024.0 * 10.0 - 1.0) } else { tenths };
    js_to_fixed(tenths / 10.0, 1)
}

/// 원본 `formatBytes`.
pub fn format_bytes(bytes: f64) -> String {
    if bytes < 1024.0 {
        return format!("{}B", js_num_to_string(bytes));
    }
    if bytes < 1024.0 * 1024.0 {
        return format!("{}KB", format_byte_unit(bytes, 1024.0, true));
    }
    if bytes < 1024.0 * 1024.0 * 1024.0 {
        return format!("{}MB", format_byte_unit(bytes, 1024.0 * 1024.0, true));
    }
    format!("{}GB", format_byte_unit(bytes, 1024.0 * 1024.0 * 1024.0, false))
}

/// 원본 `formatAge`(초 단위, 0·없음은 빈 문자열).
pub fn format_age(age_seconds: Option<f64>) -> String {
    let Some(s) = age_seconds.filter(|s| *s != 0.0 && !s.is_nan()) else { return String::new() };
    let mins = (s / 60.0).floor();
    let hours = (mins / 60.0).floor();
    let days = (hours / 24.0).floor();
    let weeks = (days / 7.0).floor();
    let months = (days / 30.0).floor();
    if months > 0.0 {
        format!("{months}mo ago")
    } else if weeks > 0.0 {
        format!("{weeks}w ago")
    } else if days > 0.0 {
        format!("{days}d ago")
    } else if hours > 0.0 {
        format!("{hours}h ago")
    } else if mins > 0.0 {
        format!("{mins}m ago")
    } else {
        "just now".to_string()
    }
}

// ── 테마 보조 ──

/// 원본 `formatStatusIcon`.
pub fn format_status_icon(status: ToolUiStatus, theme: &Theme, spinner_frame: Option<usize>) -> String {
    match status {
        ToolUiStatus::Success => theme.styled_symbol("status.success", ThemeColor::Success),
        ToolUiStatus::Error => theme.styled_symbol("status.error", ThemeColor::Error),
        ToolUiStatus::Warning => theme.styled_symbol("status.warning", ThemeColor::Warning),
        ToolUiStatus::Info => theme.styled_symbol("status.info", ThemeColor::Accent),
        ToolUiStatus::Pending => theme.styled_symbol("status.pending", ThemeColor::Muted),
        ToolUiStatus::Running => match spinner_frame {
            Some(f) => {
                let frames = theme.spinner_frames();
                frames[f % frames.len()].clone()
            }
            None => theme.styled_symbol("status.running", ThemeColor::Accent),
        },
        ToolUiStatus::Aborted => theme.styled_symbol("status.aborted", ThemeColor::Error),
    }
}

/// 원본 `wrapBrackets`.
pub fn wrap_brackets(text: &str, theme: &Theme) -> String {
    format!("{}{text}{}", theme.format().bracket_left, theme.format().bracket_right)
}

/// 원본 `formatExpandHint`: 이미 펼쳤거나 더 보일 게 없으면 빈 문자열.
pub fn format_expand_hint(theme: &Theme, expanded: bool, has_more: Option<bool>) -> String {
    if expanded || has_more == Some(false) {
        return String::new();
    }
    theme.fg(ThemeColor::Dim, &wrap_brackets(EXPAND_HINT, theme))
}

/// 원본 `formatBadge`.
pub fn format_badge(label: &str, color: ThemeColor, theme: &Theme) -> String {
    theme.fg(color, &format!("{}{label}{}", theme.format().bracket_left, theme.format().bracket_right))
}

/// 원본 `formatMoreItems`.
pub fn format_more_items(remaining: f64, item_type: &str) -> String {
    let safe = if remaining.is_finite() { remaining } else { 0.0 };
    format!("… {} more {}", js_num_to_string(safe), pluralize(item_type, safe))
}

/// 원본 `formatMeta`.
pub fn format_meta(meta: &[String], theme: &Theme) -> String {
    if meta.is_empty() {
        String::new()
    } else {
        format!(" {}", theme.fg(ThemeColor::Muted, &meta.join(theme.sep().dot)))
    }
}

fn error_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^Error:\s*").unwrap())
}

/// 원본 `formatErrorMessage`.
pub fn format_error_message(message: Option<&str>, theme: &Theme) -> String {
    let stripped = error_prefix_re().replace(message.unwrap_or(""), "").to_string();
    let clean = sanitize_text(js_trim(&stripped));
    let shown = if clean.is_empty() { "Unknown error".to_string() } else { clean };
    format!("{} {}", theme.styled_symbol("status.error", ThemeColor::Error), theme.fg(ThemeColor::Error, &format!("Error: {shown}")))
}

/// 원본 `formatEmptyMessage`.
pub fn format_empty_message(message: &str, theme: &Theme) -> String {
    format!("{} {}", theme.styled_symbol("status.warning", ThemeColor::Warning), theme.fg(ThemeColor::Muted, message))
}

/// 원본 `formatCodeFrameLine`. `marker`는 `""`·`" "`·`"*"`·`"+"`·`"-"`·`">"`.
pub fn format_code_frame_line(marker: &str, line_number: &str, content: &str, line_number_width: usize) -> String {
    let marker_text = js_trim(marker);
    let line_number_text = js_trim(line_number);
    let gutter = if !marker_text.is_empty() && !line_number_text.is_empty() {
        format!("{marker_text}{line_number_text}")
    } else if !line_number_text.is_empty() {
        line_number_text.to_string()
    } else {
        marker_text.to_string()
    };
    let w = gjc_tui::utils::visible_width(&gutter);
    let pad = (line_number_width + 1).saturating_sub(w);
    format!("{}{gutter}│{content}", " ".repeat(pad))
}

/// 탭을 기본 들여쓰기 폭 공백으로(원본 `replaceTabs`; `.editorconfig` 해석은 이식하지 않았다).
pub fn replace_tabs_text(text: &str) -> String {
    replace_tabs(text)
}

// ── 진단 표시 ──

struct ParsedDiagnostic {
    file_path: String,
    line: u64,
    col: u64,
    severity: String,
    message: String,
    code: Option<String>,
}

fn diag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+?):(\d+):(\d+)\s+\[(\w+)\]\s+(?:\[([^\]]+)\]\s+)?(.+?)(?:\s+\(([^)]+)\))?$").unwrap())
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 3,
    }
}

fn parse_diagnostic_message(msg: &str) -> Option<ParsedDiagnostic> {
    let c = diag_re().captures(msg)?;
    Some(ParsedDiagnostic {
        file_path: replace_tabs(&c[1]),
        line: c[2].parse().unwrap_or(0),
        col: c[3].parse().unwrap_or(0),
        severity: c[4].to_string(),
        message: replace_tabs(&c[6]),
        code: c.get(7).map(|m| replace_tabs(m.as_str())),
    })
}

pub struct Diagnostics {
    pub errored: bool,
    pub summary: String,
    pub messages: Vec<String>,
}

impl Diagnostics {
    /// 도구 `details.diagnostics` JSON에서 읽는다(`null`이면 없음).
    pub fn from_value(d: &serde_json::Value) -> Option<Self> {
        if d.is_null() {
            return None;
        }
        Some(Self {
            errored: super::truthy(d.get("errored")),
            summary: d.get("summary").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
            messages: d.get("messages").and_then(serde_json::Value::as_array).map(|m| m.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default(),
        })
    }
}

/// 원본 `formatDiagnostics`. `get_lang_icon`은 파일 경로 → 아이콘.
pub fn format_diagnostics(diag: &Diagnostics, expanded: bool, theme: &Theme, get_lang_icon: &dyn Fn(&str) -> String) -> String {
    if diag.messages.is_empty() {
        return String::new();
    }
    let mut by_file: Vec<(String, Vec<ParsedDiagnostic>)> = Vec::new();
    let mut unparsed: Vec<String> = Vec::new();
    for msg in &diag.messages {
        match parse_diagnostic_message(msg) {
            Some(p) => match by_file.iter_mut().find(|(f, _)| *f == p.file_path) {
                Some((_, v)) => v.push(p),
                None => by_file.push((p.file_path.clone(), vec![p])),
            },
            None => unparsed.push(replace_tabs(msg)),
        }
    }
    for (_, ds) in by_file.iter_mut() {
        // JS 정렬은 안정 정렬이고 `localeCompare`는 ICU 정렬이다. 메시지 동률 깨기만 코드 단위 비교로 근사하지 않고 `Ordering`을 그대로 쓴다.
        ds.sort_by(|a, b| severity_rank(&a.severity).cmp(&severity_rank(&b.severity)).then(a.line.cmp(&b.line)).then(a.col.cmp(&b.col)).then_with(|| locale_compare(&a.message, &b.message)));
    }
    let header_icon = if diag.errored { theme.styled_symbol("status.error", ThemeColor::Error) } else { theme.styled_symbol("status.warning", ThemeColor::Warning) };
    let summary = replace_tabs(&diag.summary);
    let mut output = format!("\n\n{header_icon} {} {}", theme.fg(ThemeColor::ToolTitle, "Diagnostics"), theme.fg(ThemeColor::Dim, &format!("({summary})")));
    let max_diags = if expanded { diag.messages.len() } else { 5 };
    let mut diags_shown = 0usize;
    let total_parsed: usize = by_file.iter().map(|(_, d)| d.len()).sum();
    let total_diags = total_parsed + unparsed.len();
    let will_show_all_remaining = total_diags <= max_diags;
    let tree = theme.tree();
    let is_tree_end = |file_idx: isize, diag_idx: Option<usize>, unparsed_idx: Option<usize>, diags_shown: usize| -> bool {
        let will_show_more = total_diags > diags_shown + 1;
        if will_show_more {
            return false;
        }
        if let Some(u) = unparsed_idx {
            return u == unparsed.len() - 1;
        }
        if let Some(d) = diag_idx {
            let is_last_diag_in_file = d == by_file[file_idx as usize].1.len() - 1;
            let is_last_file = file_idx as usize == by_file.len() - 1;
            return is_last_diag_in_file && is_last_file && unparsed.is_empty();
        }
        false
    };
    let mut fi = 0;
    while fi < by_file.len() && diags_shown < max_diags {
        let (file_path, ds) = &by_file[fi];
        let is_last_file_node = fi == by_file.len() - 1 && unparsed.is_empty() && will_show_all_remaining;
        let file_branch = if is_last_file_node { tree.last } else { tree.branch };
        let file_icon = theme.fg(ThemeColor::Muted, &get_lang_icon(file_path));
        output.push_str(&format!("\n {} {file_icon} {}", theme.fg(ThemeColor::Dim, file_branch), theme.fg(ThemeColor::Accent, file_path)));
        let mut di = 0;
        while di < ds.len() && diags_shown < max_diags {
            let d = &ds[di];
            let is_last_diag_in_file = di == ds.len() - 1;
            let at_display_limit = diags_shown + 1 >= max_diags;
            let is_last_visible = is_last_diag_in_file || at_display_limit;
            let is_very_last = is_tree_end(fi as isize, Some(di), None, diags_shown);
            let diag_branch = if is_last_file_node {
                if is_last_visible || is_very_last { format!("  {}", tree.last) } else { format!("  {}", tree.branch) }
            } else if is_last_visible || is_very_last {
                format!("{} {}", tree.vertical, tree.last)
            } else {
                format!("{} {}", tree.vertical, tree.branch)
            };
            let sev_icon = match d.severity.as_str() {
                "error" => theme.styled_symbol("status.error", ThemeColor::Error),
                "warning" => theme.styled_symbol("status.warning", ThemeColor::Warning),
                _ => theme.styled_symbol("status.info", ThemeColor::Muted),
            };
            let location = theme.fg(ThemeColor::Dim, &format!(":{}:{}", d.line, d.col));
            let code_tag = d.code.as_ref().map(|c| theme.fg(ThemeColor::Dim, &format!(" ({c})"))).unwrap_or_default();
            let msg_color = match d.severity.as_str() {
                "error" => ThemeColor::Error,
                "warning" => ThemeColor::Warning,
                _ => ThemeColor::ToolOutput,
            };
            output.push_str(&format!("\n {} {sev_icon}{location} {}{code_tag}", theme.fg(ThemeColor::Dim, &diag_branch), theme.fg(msg_color, &d.message)));
            diags_shown += 1;
            di += 1;
        }
        fi += 1;
    }
    let mut ui = 0;
    while ui < unparsed.len() && diags_shown < max_diags {
        let msg = &unparsed[ui];
        let is_very_last = is_tree_end(-1, None, Some(ui), diags_shown);
        let branch = if is_very_last { tree.last } else { tree.branch };
        let color = if msg.contains("[error]") {
            ThemeColor::Error
        } else if msg.contains("[warning]") {
            ThemeColor::Warning
        } else {
            ThemeColor::Dim
        };
        output.push_str(&format!("\n {} {}", theme.fg(ThemeColor::Dim, branch), theme.fg(color, msg)));
        diags_shown += 1;
        ui += 1;
    }
    if total_diags > diags_shown {
        let remaining = total_diags - diags_shown;
        output.push_str(&format!("\n {} {} {}", theme.fg(ThemeColor::Dim, tree.last), theme.fg(ThemeColor::Muted, &format!("… {remaining} more")), format_expand_hint(theme, false, None)));
    }
    output
}

/// JS `localeCompare` 근사: ICU 기본 순서 대신 대소문자 무시 비교 후 코드 단위 비교. 진단 메시지 동률 깨기에만 쓰인다.
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

// ── diff 보조 ──

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    pub added: usize,
    pub removed: usize,
    pub hunks: usize,
    pub lines: usize,
}

/// 원본 `getDiffStats`.
pub fn get_diff_stats(diff_text: &str) -> DiffStats {
    let lines: Vec<&str> = if diff_text.is_empty() { Vec::new() } else { diff_text.split('\n').collect() };
    let (mut added, mut removed, mut hunks, mut in_hunk) = (0, 0, 0, false);
    for line in &lines {
        let is_added = line.starts_with('+');
        let is_removed = line.starts_with('-');
        let is_change = is_added || is_removed;
        if is_added {
            added += 1;
        }
        if is_removed {
            removed += 1;
        }
        if is_change && !in_hunk {
            hunks += 1;
            in_hunk = true;
        } else if !is_change {
            in_hunk = false;
        }
    }
    DiffStats { added, removed, hunks, lines: lines.len() }
}

/// 원본 `formatDiffStats`.
pub fn format_diff_stats(added: usize, removed: usize, hunks: usize, theme: &Theme) -> String {
    let mut parts: Vec<String> = Vec::new();
    if added > 0 {
        parts.push(theme.fg(ThemeColor::ToolDiffAdded, &format!("+{added}")));
    }
    if removed > 0 {
        parts.push(theme.fg(ThemeColor::ToolDiffRemoved, &format!("-{removed}")));
    }
    if hunks > 0 {
        parts.push(theme.fg(ThemeColor::Dim, &format!("{hunks} hunk{}", if hunks != 1 { "s" } else { "" })));
    }
    parts.join(&theme.fg(ThemeColor::Dim, " / "))
}

struct DiffSegment {
    lines: Vec<String>,
    is_change: bool,
    is_ellipsis: bool,
}

fn parse_diff_segments(lines: &[&str]) -> Vec<DiffSegment> {
    let mut segments: Vec<DiffSegment> = Vec::new();
    let mut current: Option<DiffSegment> = None;
    for line in lines {
        let is_change = line.starts_with('+') || line.starts_with('-');
        let is_ellipsis = js_trim_start(line).starts_with("...");
        if is_ellipsis {
            if let Some(c) = current.take() {
                segments.push(c);
            }
            segments.push(DiffSegment { lines: vec![line.to_string()], is_change: false, is_ellipsis: true });
        } else if current.as_ref().is_none_or(|c| c.is_change != is_change) {
            if let Some(c) = current.take() {
                segments.push(c);
            }
            current = Some(DiffSegment { lines: vec![line.to_string()], is_change, is_ellipsis: false });
        } else {
            current.as_mut().unwrap().lines.push(line.to_string());
        }
    }
    if let Some(c) = current {
        segments.push(c);
    }
    segments
}

pub struct TruncatedDiff {
    pub text: String,
    pub hidden_hunks: usize,
    pub hidden_lines: usize,
}

/// 원본 `truncateDiffByHunk`.
pub fn truncate_diff_by_hunk(diff_text: &str, max_hunks: usize, max_lines: usize) -> TruncatedDiff {
    let lines: Vec<&str> = if diff_text.is_empty() { Vec::new() } else { diff_text.split('\n').collect() };
    let total = get_diff_stats(diff_text);
    if lines.len() <= max_lines && total.hunks <= max_hunks {
        return TruncatedDiff { text: diff_text.to_string(), hidden_hunks: 0, hidden_lines: 0 };
    }
    let segments = parse_diff_segments(&lines);
    let change_line_count: usize = segments.iter().filter(|s| s.is_change).map(|s| s.lines.len()).sum();
    let finish = |kept: Vec<String>| {
        let kept_stats = get_diff_stats(&kept.join("\n"));
        TruncatedDiff { text: kept.join("\n"), hidden_hunks: total.hunks.saturating_sub(kept_stats.hunks), hidden_lines: lines.len().saturating_sub(kept.len()) }
    };
    if change_line_count > max_lines {
        let mut kept: Vec<String> = Vec::new();
        let mut kept_hunks = 0;
        for seg in &segments {
            if seg.is_change {
                kept_hunks += 1;
                if kept_hunks > max_hunks {
                    break;
                }
            }
            kept.extend(seg.lines.iter().cloned());
            if kept.len() >= max_lines {
                break;
            }
        }
        return finish(kept);
    }
    let context_budget = max_lines - change_line_count;
    let context_segments: Vec<&DiffSegment> = segments.iter().filter(|s| !s.is_change && !s.is_ellipsis).collect();
    let total_context_lines: usize = context_segments.iter().map(|s| s.lines.len()).sum();
    let mut kept: Vec<String> = Vec::new();
    let mut kept_hunks = 0;
    if total_context_lines <= context_budget {
        for seg in &segments {
            if seg.is_change {
                kept_hunks += 1;
                if kept_hunks > max_hunks {
                    break;
                }
            }
            kept.extend(seg.lines.iter().cloned());
        }
    } else {
        let ratio = if !context_segments.is_empty() { context_budget as f64 / total_context_lines as f64 } else { 0.0 };
        for (i, seg) in segments.iter().enumerate() {
            if seg.is_change {
                kept_hunks += 1;
                if kept_hunks > max_hunks {
                    break;
                }
                kept.extend(seg.lines.iter().cloned());
            } else if seg.is_ellipsis {
                kept.extend(seg.lines.iter().cloned());
            } else {
                let allowed = ((seg.lines.len() as f64 * ratio).floor() as usize).max(1);
                let is_before_change = segments.get(i + 1).is_some_and(|s| s.is_change);
                let is_after_change = i > 0 && segments[i - 1].is_change;
                let n = seg.lines.len();
                if is_before_change && is_after_change {
                    let half = allowed.div_ceil(2);
                    if n > allowed {
                        kept.extend(seg.lines[..half.min(n)].iter().cloned());
                        kept.push(collapse_marker(&seg.lines[0]));
                        kept.extend(seg.lines[n.saturating_sub(half)..].iter().cloned());
                    } else {
                        kept.extend(seg.lines.iter().cloned());
                    }
                } else if is_before_change {
                    kept.extend(seg.lines[n.saturating_sub(allowed)..].iter().cloned());
                } else if is_after_change {
                    kept.extend(seg.lines[..allowed.min(n)].iter().cloned());
                } else {
                    kept.extend(seg.lines[..allowed.min(2).min(n)].iter().cloned());
                }
            }
        }
    }
    finish(kept)
}

/// `line.replace(/^(\s*\d*\s*).*/, "$1...")`
fn collapse_marker(line: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?s)^(\s*\d*\s*).*").unwrap());
    re.replace(line, "${1}...").to_string()
}

// ── 경로 ──

/// 원본 `shortenPath`(홈 디렉터리는 호출자가 넘긴다).
pub fn shorten_path(file_path: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else { return file_path.to_string() };
    let boundary = if home.ends_with('/') { home.to_string() } else { format!("{home}/") };
    if file_path == home || file_path.starts_with(&boundary) {
        return format!("~{}", &file_path[home.len()..]);
    }
    file_path.to_string()
}

/// 원본 `formatToolWorkingDirectory`: 프로젝트 안이면 상대 경로, 아니면 `~` 줄임. 프로젝트 디렉터리와 같으면 `None`.
pub fn format_tool_working_directory(workdir: Option<&str>, project_dir: &str, home: Option<&str>) -> Option<String> {
    let workdir = workdir.filter(|w| !w.is_empty())?;
    let resolved_project = normalize_path(project_dir);
    let resolved_workdir = if workdir.starts_with('/') { normalize_path(workdir) } else { normalize_path(&format!("{resolved_project}/{workdir}")) };
    if resolved_workdir == resolved_project {
        return None;
    }
    let prefix = if resolved_project.ends_with('/') { resolved_project.clone() } else { format!("{resolved_project}/") };
    let display = match resolved_workdir.strip_prefix(&prefix) {
        Some(rel) if !rel.is_empty() && !rel.starts_with("..") => rel.to_string(),
        _ => shorten_path(&resolved_workdir, home),
    };
    Some(replace_tabs(&display))
}

/// `path.resolve`의 정규화 부분(`.`·`..`·중복 `/`).
fn normalize_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

// ── 파싱 오류 ──

pub const PARSE_ERRORS_LIMIT: usize = 20;

pub fn dedupe_parse_errors(errors: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in errors {
        if !out.contains(e) {
            out.push(e.clone());
        }
    }
    out
}

pub fn format_parse_errors(errors: &[String], total: Option<usize>) -> Vec<String> {
    let deduped = dedupe_parse_errors(errors);
    if deduped.is_empty() {
        return Vec::new();
    }
    let full_count = total.unwrap_or(deduped.len());
    let capped: Vec<&String> = deduped.iter().take(PARSE_ERRORS_LIMIT).collect();
    let header = if full_count > capped.len() { format!("Parse issues ({} / {full_count}):", capped.len()) } else { "Parse issues:".to_string() };
    let mut out = vec![header];
    out.extend(capped.iter().map(|e| format!("- {e}")));
    out
}

pub fn append_parse_errors_bullet_list(lines: &mut Vec<String>, parse_errors: &[String], theme: &Theme, total: Option<usize>) {
    if parse_errors.is_empty() {
        return;
    }
    let full_count = total.unwrap_or(parse_errors.len());
    let capped = &parse_errors[..parse_errors.len().min(PARSE_ERRORS_LIMIT)];
    for e in capped {
        lines.push(theme.fg(ThemeColor::Warning, &format!("  - {e}")));
    }
    if full_count > capped.len() {
        lines.push(theme.fg(ThemeColor::Dim, &format!("  … {} more", full_count - capped.len())));
    }
}

pub fn format_parse_errors_count_label(parse_errors: &[String], total: Option<usize>) -> String {
    let full = total.unwrap_or(parse_errors.len());
    if full > PARSE_ERRORS_LIMIT { format!("{PARSE_ERRORS_LIMIT} / {full} parse issues") } else { format!("{full} parse issue{}", if full != 1 { "s" } else { "" }) }
}

/// 원본 `splitGroupsByBlankLine`.
pub fn split_groups_by_blank_line(raw_lines: &[String]) -> Vec<Vec<String>> {
    let has_separators = raw_lines.iter().any(|l| js_trim(l).is_empty());
    let mut groups: Vec<Vec<String>> = Vec::new();
    if has_separators {
        let mut current: Vec<String> = Vec::new();
        for line in raw_lines {
            if js_trim(line).is_empty() {
                if !current.is_empty() {
                    groups.push(std::mem::take(&mut current));
                }
                continue;
            }
            current.push(line.clone());
        }
        if !current.is_empty() {
            groups.push(current);
        }
    } else {
        let non_empty: Vec<String> = raw_lines.iter().filter(|l| !js_trim(l).is_empty()).cloned().collect();
        if !non_empty.is_empty() {
            groups.push(non_empty);
        }
    }
    groups
}

//! 도구 렌더러가 공유하는 표시 블록(원본 `coding-agent/src/tui/*.ts`: status-line·output-block·tree-list·file-list·code-cell·utils·types).
//! 이식하지 않은 것: SIXEL 그림 줄 처리(`utils/sixel`)와 `CachedOutputBlock`의 해시 캐시(출력이 같은 성능 장치).

use std::sync::OnceLock;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::components::Markdown;
use gjc_tui::component::Component;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, replace_tabs, truncate_to_width, visible_width, wrap_text_with_ansi};
use regex::Regex;

use super::lang_from_path::get_language_from_path;
use super::render_utils::*;
use crate::js::{js_trim, js_trim_end};
use crate::theme::Theme;
use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_tui::{get_markdown_theme, highlight_code};

/// 문자열 하나를 받아 배경 등을 입혀 돌려주는 박스 배경 함수.
type BgFn = Box<dyn Fn(&str) -> String>;
/// (표시 문구, 대상)을 받아 하이퍼링크로 감싸 돌려주는 함수.
type HyperlinkFn<'a> = &'a dyn Fn(&str, &str) -> String;

/// 원본 `State`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Pending,
    Running,
    Success,
    Error,
    Warning,
}

pub struct TreeContext {
    pub index: usize,
    pub is_last: bool,
    pub depth: usize,
}

pub fn get_tree_branch(is_last: bool, theme: &Theme) -> &str {
    if is_last { theme.tree().last } else { theme.tree().branch }
}

pub fn get_tree_continue_prefix(is_last: bool, theme: &Theme) -> String {
    if is_last { "   ".to_string() } else { format!("{}  ", theme.tree().vertical) }
}

pub fn pad_to_width(text: &str, width: usize, bg_fn: Option<&dyn Fn(&str) -> String>) -> String {
    if width == 0 {
        return bg_fn.map_or_else(|| text.to_string(), |f| f(text));
    }
    let need = width.saturating_sub(visible_width(text));
    let padded = if need > 0 { format!("{text}{}", padding(need)) } else { text.to_string() };
    bg_fn.map_or(padded.clone(), |f| f(&padded))
}

pub fn get_state_bg_color(state: State) -> ThemeBg {
    match state {
        State::Success => ThemeBg::ToolSuccessBg,
        State::Error => ThemeBg::ToolErrorBg,
        _ => ThemeBg::ToolPendingBg,
    }
}

// ── 상태 줄 ──

fn file_osc8_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\]8;[^\x1b\x07;]*;file://[^\x1b\x07\s]*(?:\x1b\\|\x07)$").unwrap())
}

fn osc8_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\]8;;(?:\x1b\\|\x07)$").unwrap())
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// 원본 `sanitizeStatusLineText`: SGR와 파일 OSC 8 하이퍼링크만 남기고 나머지 제어열·제어 문자를 지운다.
pub fn sanitize_status_line_text(text: &str) -> String {
    // `/[\r\n\t]+/gu → " "` 뒤 방향 제어 문자 제거.
    let mut flat = String::with_capacity(text.len());
    let mut in_ws = false;
    for c in text.chars() {
        if matches!(c, '\r' | '\n' | '\t') {
            if !in_ws {
                flat.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            flat.push(c);
        }
    }
    let n: Vec<char> = flat.chars().filter(|c| !is_bidi_control(*c)).collect();
    let length = n.len();
    let mut result = String::new();
    let mut index = 0;
    while index < length {
        let ch = n[index];
        let code = ch as u32;
        if ch == '\x1b' {
            if index + 1 >= length {
                index += 1;
                continue;
            }
            let next = n[index + 1];
            if next == '[' {
                let mut cursor = index + 2;
                while cursor < length && (n[cursor].is_ascii_digit() || n[cursor] == ';' || n[cursor] == ':') {
                    cursor += 1;
                }
                if cursor < length && n[cursor] == 'm' {
                    result.extend(&n[index..=cursor]);
                    index = cursor + 1;
                    continue;
                }
                while cursor < length && (n[cursor] as u32) < 0x40 {
                    cursor += 1;
                }
                if cursor < length && (0x40..=0x7e).contains(&(n[cursor] as u32)) {
                    cursor += 1;
                }
                index = cursor;
                continue;
            }
            if next == ']' || next == 'P' {
                let mut cursor = index + 2;
                while cursor < length {
                    if n[cursor] == '\x07' {
                        cursor += 1;
                        break;
                    }
                    if n[cursor] == '\x1b' && cursor + 1 < length && n[cursor + 1] == '\\' {
                        cursor += 2;
                        break;
                    }
                    if n[cursor] == '\x1b' {
                        break;
                    }
                    cursor += 1;
                }
                if next == ']' {
                    let seq: String = n[index..cursor].iter().collect();
                    if file_osc8_re().is_match(&seq) || osc8_close_re().is_match(&seq) {
                        result.push_str(&seq);
                    } else if !(seq.ends_with('\x07') || seq.ends_with("\x1b\\")) {
                        index += 1;
                        continue;
                    }
                }
                index = cursor;
                continue;
            }
            index += 1;
            continue;
        }
        if code < 0x20 || code == 0x7f {
            index += 1;
            continue;
        }
        if (0x80..=0x9f).contains(&code) {
            if code == 0x9d || code == 0x90 {
                index += 1;
                while index < length && n[index] as u32 != 0x9c && n[index] != '\x07' && !(n[index] == '\x1b' && index + 1 < length && n[index + 1] == '\\') {
                    index += 1;
                }
                if index < length {
                    if n[index] == '\x1b' && index + 1 < length && n[index + 1] == '\\' {
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                continue;
            }
            index += 1;
            continue;
        }
        result.push(ch);
        index += 1;
    }
    result
}

#[derive(Default, Clone)]
pub struct StatusLineOptions {
    pub icon: Option<ToolUiStatus>,
    pub spinner_frame: Option<usize>,
    pub title: String,
    pub title_color: Option<ThemeColor>,
    pub description: Option<String>,
    pub badge: Option<(String, ThemeColor)>,
    pub meta: Vec<String>,
}

/// 원본 `renderStatusLine`.
pub fn render_status_line(o: &StatusLineOptions, theme: &Theme) -> String {
    let icon = o.icon.map(|i| format_status_icon(i, theme, o.spinner_frame)).unwrap_or_default();
    let title = theme.fg(o.title_color.unwrap_or(ThemeColor::Accent), &sanitize_status_line_text(&o.title));
    let mut line = if icon.is_empty() { title } else { format!("{icon} {title}") };
    if let Some(d) = o.description.as_deref().filter(|d| !d.is_empty()) {
        line.push_str(&format!(": {}", theme.fg(ThemeColor::Muted, &sanitize_status_line_text(d))));
    }
    if let Some((label, color)) = &o.badge {
        line.push_str(&format!(" {}", theme.fg(*color, &format!("{}{}{}", theme.format().bracket_left, sanitize_status_line_text(label), theme.format().bracket_right))));
    }
    let meta: Vec<String> = o.meta.iter().map(|m| sanitize_status_line_text(m)).filter(|v| !js_trim(v).is_empty()).collect();
    if !meta.is_empty() {
        line.push_str(&format!(" {}", theme.fg(ThemeColor::Dim, &meta.join(theme.sep().dot))));
    }
    line
}

// ── 테두리 출력 블록 ──

pub struct Section {
    pub label: Option<String>,
    pub lines: Vec<String>,
}

pub struct OutputBlockOptions {
    pub header: Option<String>,
    pub header_meta: Option<String>,
    pub state: Option<State>,
    pub sections: Vec<Section>,
    pub width: usize,
    pub apply_bg: bool,
}

impl OutputBlockOptions {
    pub fn new(width: usize) -> Self {
        Self { header: None, header_meta: None, state: None, sections: Vec::new(), width, apply_bg: true }
    }
}

/// 원본 `getOutputBlockContentWidth`.
pub fn get_output_block_content_width(width: usize, theme: &Theme) -> usize {
    let border_width = visible_width(&format!("{} ", theme.box_sharp().vertical)) + visible_width(theme.box_sharp().vertical);
    width.saturating_sub(border_width)
}

fn sgr_reset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[(?:0)?m").unwrap())
}

/// 원본 `renderOutputBlock`.
pub fn render_output_block(o: &OutputBlockOptions, theme: &Theme) -> Vec<String> {
    let bx = theme.box_sharp();
    let h = bx.horizontal;
    let v = bx.vertical;
    let cap = h.repeat(3);
    let line_width = o.width;
    let border_color = match o.state {
        Some(State::Error) => ThemeColor::Error,
        Some(State::Warning) => ThemeColor::Warning,
        Some(State::Running) | Some(State::Pending) => ThemeColor::Accent,
        _ => ThemeColor::Dim,
    };
    let border = |t: &str| theme.fg(border_color, t);
    let bg_fn: Option<BgFn> = match (o.state, o.apply_bg) {
        (Some(state), true) => {
            let bg_ansi = theme.get_bg_ansi(get_state_bg_color(state)).to_string();
            Some(Box::new(move |text: &str| {
                let stabilized = sgr_reset_re().replace_all(text, |c: &regex::Captures| format!("{}{bg_ansi}", &c[0])).replace("\x1b[49m", &format!("\x1b[49m{bg_ansi}"));
                format!("{bg_ansi}{stabilized}\x1b[49m")
            }))
        }
        _ => None,
    };
    let bg = bg_fn.as_deref();

    let build_bar_line = |left_char: &str, right_char: &str, label: Option<&str>, meta: Option<&str>| -> String {
        let left = border(&format!("{left_char}{cap}"));
        let right = border(right_char);
        if line_width == 0 {
            return format!("{left}{right}");
        }
        let parts: Vec<&str> = [label, meta].into_iter().flatten().filter(|s| !s.is_empty()).collect();
        let label_text = parts.join(theme.sep().dot);
        let raw_label = if !label_text.is_empty() { format!(" {label_text} ") } else { " ".to_string() };
        let (lw, rw) = (visible_width(&left), visible_width(&right));
        let max_label_width = line_width.saturating_sub(lw + rw);
        let trimmed = truncate_to_width(&raw_label, max_label_width, Ellipsis::Unicode, false);
        let label_width = visible_width(&trimmed);
        let fill = line_width.saturating_sub(lw + label_width + rw);
        format!("{left}{trimmed}{}{right}", border(&h.repeat(fill)))
    };

    let content_prefix = border(&format!("{v} "));
    let content_suffix = border(v);
    let content_width = get_output_block_content_width(line_width, theme);
    let mut lines: Vec<String> = Vec::new();
    lines.push(pad_to_width(&build_bar_line(bx.top_left, bx.top_right, o.header.as_deref(), o.header_meta.as_deref()), line_width, bg));

    let empty = [Section { label: None, lines: Vec::new() }];
    let sections: &[Section] = if o.sections.is_empty() { &empty } else { &o.sections };
    for section in sections {
        if let Some(label) = section.label.as_deref().filter(|l| !l.is_empty()) {
            lines.push(pad_to_width(&build_bar_line(bx.tee_right, bx.tee_left, Some(label), None), line_width, bg));
        }
        for line in section.lines.iter().flat_map(|l| l.split('\n')) {
            for wrapped in wrap_text_with_ansi(js_trim_end(line), content_width) {
                let inner = padding(content_width.saturating_sub(visible_width(&wrapped)));
                let full = format!("{content_prefix}{wrapped}{inner}{content_suffix}");
                lines.push(pad_to_width(&full, line_width, bg));
            }
        }
    }
    let bottom_left = border(&format!("{}{cap}", bx.bottom_left));
    let bottom_right = border(bx.bottom_right);
    let fill = line_width.saturating_sub(visible_width(&bottom_left) + visible_width(&bottom_right));
    lines.push(pad_to_width(&format!("{bottom_left}{}{bottom_right}", border(&h.repeat(fill))), line_width, bg));
    lines
}

// ── 트리 목록 · 파일 목록 ──

pub struct TreeListOptions<'a, T> {
    pub items: &'a [T],
    pub expanded: bool,
    pub max_collapsed: usize,
    pub max_collapsed_lines: Option<usize>,
    pub item_type: &'a str,
    /// 항목당 줄 수는 `is_last`에 따라 달라지면 안 된다. 문자열 항목은 호출자가 먼저 `sanitize_text`를 건다(원본 `sanitizeTreeItem`).
    pub render_item: &'a dyn Fn(&T, &TreeContext) -> Vec<String>,
}

/// 원본 `renderTreeList`.
pub fn render_tree_list<T>(o: &TreeListOptions<'_, T>, theme: &Theme) -> Vec<String> {
    let max_items = if o.expanded { o.items.len() } else { o.items.len().min(o.max_collapsed) };
    let budget = if !o.expanded { o.max_collapsed_lines } else { None };
    let pre: Vec<Vec<String>> = (0..max_items).map(|i| (o.render_item)(&o.items[i], &TreeContext { index: i, is_last: false, depth: 0 })).collect();
    let mut fitting = max_items;
    let mut fitted_lines = 0;
    if let Some(budget) = budget {
        fitting = 0;
        for (i, item_lines) in pre.iter().enumerate().take(max_items) {
            let count = item_lines.len();
            let remaining_after = o.items.len() - (i + 1);
            let reserved = if remaining_after > 0 { 1 } else { 0 };
            if fitted_lines + count + reserved > budget {
                break;
            }
            fitted_lines += count;
            fitting = i + 1;
        }
    }
    let remaining = o.items.len() - fitting;
    let has_summary = !o.expanded && remaining > 0 && budget.is_none_or(|b| fitted_lines < b);
    let mut lines: Vec<String> = Vec::new();
    for (i, item_lines) in pre.iter().enumerate().take(fitting) {
        let is_last = !has_summary && i == fitting - 1;
        let branch = get_tree_branch(is_last, theme);
        let prefix = format!("{} ", theme.fg(ThemeColor::Dim, branch));
        let cont = theme.fg(ThemeColor::Dim, &get_tree_continue_prefix(is_last, theme));
        if item_lines.is_empty() {
            continue;
        }
        lines.push(format!("{prefix}{}", replace_tabs(&item_lines[0])));
        for l in &item_lines[1..] {
            lines.push(format!("{cont}{}", replace_tabs(l)));
        }
    }
    if has_summary {
        lines.push(format!("{} {}", theme.fg(ThemeColor::Dim, theme.tree().last), theme.fg(ThemeColor::Muted, &format_more_items(remaining as f64, o.item_type))));
    }
    lines
}

pub struct FileEntry {
    pub path: String,
    pub abs_path: Option<String>,
    pub is_directory: Option<bool>,
    pub meta: Option<String>,
}

fn sanitize_file_label(text: &str) -> String {
    // `[\r\n\u2028\u2029]+`는 연속된 줄 바꿈을 공백 하나로 접는다.
    let mut out = String::new();
    let mut prev_break = false;
    for c in text.chars() {
        let is_break = matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}');
        if is_break {
            if !prev_break {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
        prev_break = is_break;
    }
    sanitize_text(&out)
}

/// 원본 `renderFileList`.
pub fn render_file_list(files: &[FileEntry], expanded: bool, max_collapsed: usize, show_icons: bool, hyperlink_fn: Option<HyperlinkFn>, theme: &Theme) -> Vec<String> {
    render_tree_list(
        &TreeListOptions {
            items: files,
            expanded,
            max_collapsed,
            max_collapsed_lines: None,
            item_type: "file",
            render_item: &|entry, _| {
                let display_path = sanitize_file_label(&entry.path);
                let is_directory = entry.is_directory.unwrap_or_else(|| display_path.ends_with('/'));
                let lang = if is_directory { None } else { get_language_from_path(&display_path) };
                let icon = if !show_icons {
                    String::new()
                } else if is_directory {
                    theme.fg(ThemeColor::Accent, theme.icon().folder)
                } else {
                    theme.fg(ThemeColor::Muted, theme.get_lang_icon(lang))
                };
                let label_color = if is_directory { ThemeColor::Accent } else { ThemeColor::ToolOutput };
                let safe_meta = entry.meta.as_deref().filter(|m| !m.is_empty()).map(sanitize_file_label).unwrap_or_default();
                let meta = if safe_meta.is_empty() { String::new() } else { format!(" {}", theme.fg(ThemeColor::Dim, &safe_meta)) };
                let icon_prefix = if icon.is_empty() { String::new() } else { format!("{icon} ") };
                let path_str = theme.fg(label_color, &display_path);
                let linked = match (&entry.abs_path, hyperlink_fn) {
                    (Some(a), Some(f)) => f(a, &path_str),
                    _ => path_str,
                };
                vec![format!("{icon_prefix}{linked}{meta}")]
            },
        },
        theme,
    )
}

// ── 코드 셀 ──

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CellStatus {
    Pending,
    Running,
    Warning,
    Complete,
    Error,
}

pub struct CodeCellOptions<'a> {
    pub code: &'a str,
    pub language: Option<&'a str>,
    pub index: Option<usize>,
    pub total: Option<usize>,
    pub title: Option<&'a str>,
    pub status: Option<CellStatus>,
    pub spinner_frame: Option<usize>,
    pub duration: Option<f64>,
    pub output: Option<&'a str>,
    pub output_max_lines: usize,
    pub code_max_lines: usize,
    pub expanded: bool,
    pub width: usize,
}

impl<'a> CodeCellOptions<'a> {
    pub fn new(code: &'a str, width: usize) -> Self {
        Self { code, language: None, index: None, total: None, title: None, status: None, spinner_frame: None, duration: None, output: None, output_max_lines: 6, code_max_lines: 12, expanded: false, width }
    }
}

fn cell_state(status: Option<CellStatus>) -> Option<State> {
    Some(match status? {
        CellStatus::Complete => State::Success,
        CellStatus::Error => State::Error,
        CellStatus::Warning => State::Warning,
        CellStatus::Running => State::Running,
        CellStatus::Pending => State::Pending,
    })
}

fn format_cell_header(index: Option<usize>, total: Option<usize>, title: Option<&str>, status: Option<CellStatus>, spinner_frame: Option<usize>, duration: Option<f64>, theme: &Theme) -> (String, Option<String>) {
    let mut parts: Vec<String> = Vec::new();
    if let Some(status) = status {
        let icon = format_status_icon(
            match status {
                CellStatus::Complete => ToolUiStatus::Success,
                CellStatus::Error => ToolUiStatus::Error,
                CellStatus::Warning => ToolUiStatus::Warning,
                CellStatus::Running => ToolUiStatus::Running,
                CellStatus::Pending => ToolUiStatus::Pending,
            },
            theme,
            spinner_frame,
        );
        if matches!(status, CellStatus::Pending | CellStatus::Running) {
            let word = if status == CellStatus::Pending { "pending" } else { "running" };
            parts.push(format!("{icon} {}", theme.fg(ThemeColor::Muted, word)));
        } else {
            parts.push(icon);
        }
    }
    if let (Some(i), Some(t)) = (index, total) {
        parts.push(theme.fg(ThemeColor::Accent, &format!("[{}/{t}]", i + 1)));
    }
    if let Some(t) = title.filter(|t| !t.is_empty()) {
        parts.push(theme.fg(ThemeColor::ToolTitle, t));
    }
    let header_title = if parts.is_empty() { theme.fg(ThemeColor::ToolTitle, "Code") } else { parts.join(" ") };
    match duration {
        None => (header_title, None),
        Some(d) => (header_title, Some(theme.fg(ThemeColor::Dim, &format!("({})", format_duration(d))))),
    }
}

/// 캐리지 리턴 덮어쓰기를 접고 줄로 나눈다(`split(/\r?\n/)` + 마지막 `\r` 뒤 조각).
fn sanitize_terminal_lines(text: &str) -> Vec<String> {
    text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).map(|l| match l.rfind('\r') {
        Some(i) => l[i + 1..].to_string(),
        None => l.to_string(),
    }).collect()
}

fn output_section_lines(output: Option<&str>, o_max: usize, expanded: bool, theme: &Theme) -> Vec<String> {
    let mut out_lines: Vec<String> = Vec::new();
    if let Some(output) = output.filter(|o| !js_trim(o).is_empty()) {
        let raw = sanitize_terminal_lines(output);
        let max_lines = if expanded { raw.len() } else { raw.len().min(o_max) };
        out_lines.extend(raw[..max_lines].iter().map(|l| if l.contains("\x1b[") { replace_tabs(l) } else { theme.fg(ThemeColor::ToolOutput, &replace_tabs(l)) }));
        let remaining = raw.len() - max_lines;
        if remaining > 0 {
            let hint = format_expand_hint(theme, expanded, Some(remaining > 0));
            let more = format!("{}{}", format_more_items(remaining as f64, "line"), if hint.is_empty() { String::new() } else { format!(" {hint}") });
            out_lines.push(theme.fg(ThemeColor::Dim, &more));
        }
    }
    out_lines
}

/// 원본 `renderCodeCell`.
pub fn render_code_cell(o: &CodeCellOptions<'_>, theme: &Theme) -> Vec<String> {
    let (title, meta) = format_cell_header(o.index, o.total, o.title, o.status, o.spinner_frame, o.duration, theme);
    let state = cell_state(o.status);
    let normalized = replace_tabs(o.code);
    let raw: Vec<String> = sanitize_terminal_lines(&normalized).iter().map(|l| sanitize_text(l)).collect();
    let max_code = if o.expanded { raw.len() } else { raw.len().min(o.code_max_lines) };
    let visible = raw[..max_code].join("\n");
    let mut code_lines = highlight_code(&visible, o.language);
    let hidden = raw.len() - max_code;
    if hidden > 0 {
        let hint = format_expand_hint(theme, o.expanded, Some(hidden > 0));
        let more = format!("{}{}", format_more_items(hidden as f64, "line"), if hint.is_empty() { String::new() } else { format!(" {hint}") });
        code_lines.push(theme.fg(ThemeColor::Dim, &more));
    }
    let output_lines = output_section_lines(o.output, o.output_max_lines, o.expanded, theme);
    let mut sections = vec![Section { label: None, lines: code_lines }];
    if !output_lines.is_empty() {
        sections.push(Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Output")), lines: output_lines });
    }
    render_output_block(&OutputBlockOptions { header: Some(title), header_meta: meta, state, sections, width: o.width, apply_bg: true }, theme)
}

pub struct MarkdownCellOptions<'a> {
    pub content: &'a str,
    pub index: Option<usize>,
    pub total: Option<usize>,
    pub title: Option<&'a str>,
    pub status: Option<CellStatus>,
    pub spinner_frame: Option<usize>,
    pub duration: Option<f64>,
    pub output: Option<&'a str>,
    pub output_max_lines: usize,
    pub content_max_lines: usize,
    pub expanded: bool,
    pub width: usize,
}

/// 원본 `renderMarkdownCell`.
pub fn render_markdown_cell(o: &MarkdownCellOptions<'_>, theme: &Theme) -> Vec<String> {
    let (title, meta) = format_cell_header(o.index, o.total, o.title, o.status, o.spinner_frame, o.duration, theme);
    let state = cell_state(o.status);
    let inner_width = o.width.saturating_sub(3).max(20);
    let source = sanitize_text(&o.content.replace("\r\n", "\n").replace('\r', "\n"));
    let all_lines = if !js_trim(&source).is_empty() { Markdown::new(&source, 0, 0, get_markdown_theme(), None, 2).render(inner_width) } else { Vec::new() };
    let max_content = if o.expanded { all_lines.len() } else { all_lines.len().min(o.content_max_lines) };
    let mut content_lines: Vec<String> = all_lines[..max_content].to_vec();
    let hidden = all_lines.len() - max_content;
    if hidden > 0 {
        let hint = format_expand_hint(theme, o.expanded, Some(hidden > 0));
        let more = format!("{}{}", format_more_items(hidden as f64, "line"), if hint.is_empty() { String::new() } else { format!(" {hint}") });
        content_lines.push(theme.fg(ThemeColor::Dim, &more));
    }
    let output_lines = output_section_lines(o.output, o.output_max_lines, o.expanded, theme);
    let mut sections = vec![Section { label: None, lines: content_lines }];
    if !output_lines.is_empty() {
        sections.push(Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Output")), lines: output_lines });
    }
    render_output_block(&OutputBlockOptions { header: Some(title), header_meta: meta, state, sections, width: o.width, apply_bg: true }, theme)
}

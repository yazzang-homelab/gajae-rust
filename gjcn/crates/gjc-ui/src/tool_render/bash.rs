//! `bash` 렌더러(원본 `tools/bash.ts:2976-3286`, `createShellRenderer`의 `compactCommand` 경로).
//! 이식하지 않은 것: SIXEL 출력 줄 통과(`TERMINAL.imageProtocol === Sixel`일 때만 달라진다). 줄이는 `Text` 캐시는 출력이 같은 성능 장치다.

use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::OnceLock;

use gjc_tools::meta::OutputMeta;
use gjc_tui::component::Component;
use gjc_tui::components::Text;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width, visible_width};
use regex::Regex;
use serde_json::{Map, Value};

use super::read::format_styled_truncation_warning;
use super::render_utils::*;
use super::tui_blocks::{OutputBlockOptions, Section, State, StatusLineOptions, get_output_block_content_width, render_output_block, render_status_line};
use super::{FnComponent, RenderOptions, ToolRenderer, ToolResultView, js_to_string, truthy};
use crate::components::visual_truncate::truncate_to_visual_lines;
use crate::js::{js_trim, js_trim_end};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_tui::highlight_code;

/// 원본 `BASH_DEFAULT_PREVIEW_LINES`.
pub const BASH_DEFAULT_PREVIEW_LINES: usize = 10;
const BASH_COLLAPSED_COMMAND_MAX_VISUAL_ROWS: usize = 5;
const BASH_COMMAND_SENTINEL_MAX_VISUAL_ROWS: usize = 3;

fn escape_bash_env_value_for_display(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`")
}

/// `a.localeCompare(b)` 근사: 환경 변수 이름(`[A-Za-z0-9_]`)에만 쓴다. ICU 순서는 `_` < 숫자 < 글자, 대소문자는 먼저 무시하고 동률이면 소문자가 앞.
fn env_name_compare(a: &str, b: &str) -> Ordering {
    fn primary(c: char) -> u32 {
        match c {
            '_' => 0,
            '0'..='9' => 1 + (c as u32 - '0' as u32),
            _ => 11 + (c.to_ascii_lowercase() as u32 - 'a' as u32),
        }
    }
    let by_primary = a.chars().map(primary).cmp(b.chars().map(primary));
    by_primary.then_with(|| {
        for (x, y) in a.chars().zip(b.chars()) {
            if x != y {
                // 소문자가 앞.
                return if x.is_ascii_lowercase() { Ordering::Less } else { Ordering::Greater };
            }
        }
        Ordering::Equal
    })
}

fn format_bash_env_assignments(env: Option<&Map<String, Value>>) -> String {
    let Some(env) = env.filter(|e| !e.is_empty()) else { return String::new() };
    let mut entries: Vec<(&String, &Value)> = env.iter().collect();
    entries.sort_by(|(a, _), (b, _)| env_name_compare(a, b));
    entries.iter().map(|(k, v)| format!("{k}=\"{}\"", escape_bash_env_value_for_display(&js_to_string(v)))).collect::<Vec<_>>().join(" ")
}

fn unescape_partial_json_string(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' {
            out.push(c);
            i += 1;
            continue;
        }
        let Some(&next) = chars.get(i + 1) else {
            out.push('\\');
            break;
        };
        i += 1;
        match next {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let hex: String = chars.iter().skip(i + 1).take(4).collect();
                if hex.chars().count() == 4 && hex.chars().all(|h| h.is_ascii_hexdigit()) {
                    // 원본 `String.fromCharCode`: 서러게이트 단독은 대체 문자로 둔다.
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap_or('\u{fffd}'));
                    i += 4;
                } else {
                    out.push_str("\\u");
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    out
}

fn env_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""env"\s*:\s*\{"#).unwrap())
}

fn env_entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""([A-Za-z_][A-Za-z0-9_]*)"\s*:\s*"((?:\\.|[^"\\])*)(?:"|$)"#).unwrap())
}

/// 원본 `extractPartialBashEnv`.
fn extract_partial_bash_env(partial_json: Option<&str>) -> Option<Map<String, Value>> {
    let partial = partial_json.filter(|p| !p.is_empty())?;
    let env_start = env_start_re().find(partial)?.start();
    let object_start = env_start + partial[env_start..].find('{')?;
    let body = &partial[object_start + 1..];
    let mut env = Map::new();
    for m in env_entry_re().captures_iter(body) {
        env.insert(m[1].to_string(), Value::String(unescape_partial_json_string(&m[2])));
    }
    (!env.is_empty()).then_some(env)
}

/// 원본 `getBashEnvForDisplay`.
fn get_bash_env_for_display(args: &Value) -> Option<Map<String, Value>> {
    let partial_env = extract_partial_bash_env(args.get("__partialJson").and_then(Value::as_str));
    let env = args.get("env").and_then(Value::as_object).cloned();
    match (partial_env, env) {
        (Some(mut p), Some(e)) => {
            for (k, v) in e {
                p.insert(k, v);
            }
            Some(p)
        }
        (None, e) => e,
        (p, None) => p,
    }
}

/// 원본 `formatBashCommandLines`.
fn format_bash_command_lines(args: &Value, o: &RenderOptions, theme: &Theme) -> Vec<String> {
    let command = replace_tabs(args.get("command").filter(|v| truthy(Some(v))).map_or_else(|| "…".to_string(), js_to_string).as_str());
    let display_workdir = format_tool_working_directory(args.get("cwd").and_then(Value::as_str), o.project_dir.as_deref().unwrap_or(""), o.home.as_deref());
    let env_assignments = format_bash_env_assignments(get_bash_env_for_display(args).as_ref());
    let mut prefix_parts = vec!["$".to_string()];
    if let Some(w) = display_workdir {
        prefix_parts.push(format!("cd {w} &&"));
    }
    if !env_assignments.is_empty() {
        prefix_parts.push(env_assignments);
    }
    let prefix = theme.fg(ThemeColor::Dim, &format!("{} ", prefix_parts.join(" ")));
    let highlighted = highlight_code(&command, Some("bash"));
    if highlighted.is_empty() {
        return vec![js_trim_end(&prefix).to_string()];
    }
    highlighted.into_iter().enumerate().map(|(i, line)| if i == 0 { format!("{prefix}{line}") } else { line }).collect()
}

fn format_bash_expand_action_hint(max_width: usize, o: &RenderOptions) -> String {
    let hint = match o.expand_key.as_deref().filter(|k| !k.is_empty()) {
        Some(k) => format!("{k} to expand"),
        None => "expand tools".to_string(),
    };
    if visible_width(&hint) > max_width.max(1) { "expand tools".to_string() } else { hint }
}

fn render_text(s: &str, width: usize) -> Vec<String> {
    Text::new(s, 0, 0, None).render(width)
}

/// 원본 `renderBashCommandProjection`.
fn project_bash_command(command_lines: &[String], width: usize, expanded: bool, action_hint: &str, theme: &Theme) -> Vec<String> {
    let render_width = width.max(1);
    let visual = render_text(&command_lines.join("\n"), render_width);
    if expanded || visual.len() <= BASH_COLLAPSED_COMMAND_MAX_VISUAL_ROWS {
        return visual;
    }
    let retained = &visual[..BASH_COLLAPSED_COMMAND_MAX_VISUAL_ROWS];
    let omitted = visual.len() - retained.len();
    let mut sentinel = render_text(&theme.fg(ThemeColor::Dim, &format!("… {omitted} command rows omitted\n{action_hint}")), render_width);
    if sentinel.len() > BASH_COMMAND_SENTINEL_MAX_VISUAL_ROWS {
        sentinel = render_text(&theme.fg(ThemeColor::Dim, &format!("… {omitted} rows omitted\nexpand tools")), render_width);
    }
    if sentinel.len() > BASH_COMMAND_SENTINEL_MAX_VISUAL_ROWS {
        sentinel = vec![theme.fg(ThemeColor::Dim, &truncate_to_width(&format!("… +{omitted}"), render_width, Ellipsis::Unicode, false)), theme.fg(ThemeColor::Dim, &truncate_to_width("expand tools", render_width, Ellipsis::Unicode, false))];
    }
    retained.iter().cloned().chain(sentinel).collect()
}

fn strip_output_notice(text: &str, meta: Option<&OutputMeta>) -> String {
    let Some(meta) = meta else { return text.to_string() };
    let notice = gjc_tools::meta::format_output_notice(meta);
    if notice.is_empty() {
        return text.to_string();
    }
    match js_trim_end(text).strip_suffix(js_trim_end(&notice)) {
        Some(prefix) => prefix.to_string(),
        None => text.to_string(),
    }
}

fn render_context_bool(o: &RenderOptions, key: &str) -> Option<bool> {
    o.render_context.as_ref()?.get(key)?.as_bool()
}

pub struct BashRenderer;

impl ToolRenderer for BashRenderer {
    fn render_call(&self, args: &Value, o: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component> {
        let header = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Bash".into(), ..Default::default() }, theme);
        let command_lines = format_bash_command_lines(args, o, theme);
        let expanded = render_context_bool(o, "expanded").unwrap_or(o.expanded);
        let theme = theme.clone();
        let o = o.clone();
        Box::new(FnComponent(move |width| {
            let hint = format_bash_expand_action_hint(width, &o);
            std::iter::once(header.clone()).chain(project_bash_command(&command_lines, width, expanded, &hint, &theme)).collect()
        }))
    }

    fn render_result(&self, result: &ToolResultView, o: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component> {
        let cmd_lines = args.map(|a| format_bash_command_lines(a, o, theme));
        let is_error = result.is_error;
        let icon = if o.is_partial { ToolUiStatus::Pending } else if is_error { ToolUiStatus::Error } else { ToolUiStatus::Success };
        let header = render_status_line(&StatusLineOptions { icon: Some(icon), title: "Bash".into(), ..Default::default() }, theme);
        let details = result.details.clone();
        let meta = OutputMeta::from_details(details.as_ref());
        let first_text = result.first_text().map(str::to_string);
        let o = o.clone();
        let theme = theme.clone();
        Box::new(FnComponent(move |width| {
            let rc = o.render_context.as_ref();
            let expanded = render_context_bool(&o, "expanded").unwrap_or(o.expanded);
            let preview_lines = rc.and_then(|c| c.get("previewLines")).and_then(Value::as_f64).map_or(BASH_DEFAULT_PREVIEW_LINES, |p| p.max(0.0) as usize);
            let command_lines: Vec<String> = match &cmd_lines {
                Some(c) => project_bash_command(c, get_output_block_content_width(width, &theme), expanded, &format_bash_expand_action_hint(get_output_block_content_width(width, &theme), &o), &theme),
                None => Vec::new(),
            };
            let raw_output = rc.and_then(|c| c.get("output")).and_then(Value::as_str).map(str::to_string).or_else(|| first_text.clone()).unwrap_or_default();
            let output = strip_output_notice(&raw_output, meta.as_ref());
            let display_output = js_trim_end(&output);
            let showing_full_output = expanded && rc.and_then(|c| c.get("isFullOutput")).and_then(Value::as_bool) == Some(true);

            let d = |k: &str| details.as_ref().and_then(|d| d.get(k));
            let timeout_seconds = d("timeoutSeconds").and_then(Value::as_f64).or_else(|| rc.and_then(|c| c.get("timeout")).and_then(Value::as_f64));
            let requested = d("requestedTimeoutSeconds").and_then(Value::as_f64);
            let timeout_line = timeout_seconds.map(|t| {
                let n = crate::js::js_num_to_string;
                let label = match requested {
                    Some(r) if r != t => format!("Timeout: {}s (requested {}s clamped)", n(t), n(r)),
                    _ => format!("Timeout: {}s", n(t)),
                };
                theme.fg(ThemeColor::Dim, &format!("{}{label}{}", theme.format().bracket_left, theme.format().bracket_right))
            });
            let mut warning_line: Option<String> = None;
            if meta.as_ref().is_some_and(|m| m.truncation.is_some()) && !showing_full_output {
                warning_line = format_styled_truncation_warning(meta.as_ref(), &theme);
            }

            let mut output_lines: Vec<String> = Vec::new();
            if !js_trim(display_output).is_empty() {
                let raw_lines: Vec<&str> = display_output.split('\n').collect();
                if expanded {
                    output_lines.extend(raw_lines.iter().map(|l| theme.fg(ThemeColor::ToolOutput, &replace_tabs(l))));
                } else {
                    let styled = raw_lines.iter().map(|l| theme.fg(ThemeColor::ToolOutput, &replace_tabs(l))).collect::<Vec<_>>().join("\n");
                    let r = truncate_to_visual_lines(&styled, preview_lines, width, 0);
                    if r.skipped_count > 0 {
                        output_lines.push(theme.fg(
                            ThemeColor::Dim,
                            &format!("… ({} earlier lines, showing {} of {}) ({})", r.skipped_count, r.visual_lines.len(), r.skipped_count + r.visual_lines.len(), format_bash_expand_action_hint(get_output_block_content_width(width, &theme), &o)),
                        ));
                    }
                    output_lines.extend(r.visual_lines);
                }
            }
            output_lines.extend(timeout_line);
            output_lines.extend(warning_line);

            render_output_block(
                &OutputBlockOptions {
                    header: Some(header.clone()),
                    header_meta: None,
                    state: Some(if o.is_partial { State::Pending } else if is_error { State::Error } else { State::Success }),
                    sections: vec![Section { label: None, lines: command_lines }, Section { label: Some(theme.fg(ThemeColor::ToolTitle, "Output")), lines: output_lines }],
                    width,
                    apply_bg: true,
                },
                &theme,
            )
        }))
    }

    fn merge_call_and_result(&self) -> bool {
        true
    }
    fn inline(&self) -> bool {
        true
    }
}

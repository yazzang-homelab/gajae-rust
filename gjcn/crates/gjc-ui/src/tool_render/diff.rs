//! diff 문자열 렌더(원본 `modes/components/diff.ts`): 줄 번호 칸·색·단어 단위 반전 강조·들여쓰기 표시.
//! 문자열 인덱스는 JS와 같게 UTF-16 코드 단위로 센다. `.editorconfig` 탭 너비는 해석하지 않는다(기본 너비만).
//! 맥락 줄은 파일 경로에서 언어를 찾으면 `highlight_code`로 구간 단위 강조한다(언어를 찾으면 들여쓰기 표시를 쓰지 않는 분기는 원본 그대로).

use std::sync::OnceLock;

use gjc_core::sanitize::sanitize_text;
use gjc_tui::text::DEFAULT_TAB_WIDTH;
use regex::Regex;

use super::lang_from_path::get_language_from_path;
use super::render_utils::format_code_frame_line;
use crate::diff_words::diff_words_u16;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_tui::highlight_code;

const DIM: &str = "\x1b[2m";
const DIM_OFF: &str = "\x1b[22m";
const LONG_LINE_FAST_PATH_LIMIT: usize = 500;

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn from16(v: &[u16]) -> String {
    String::from_utf16_lossy(v)
}

/// JS `\s`.
fn is_js_space(c: u16) -> bool {
    matches!(c, 0x09..=0x0d | 0x20 | 0xa0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff)
}

fn replace_tabs(text: &str) -> String {
    text.replace('\t', &" ".repeat(DEFAULT_TAB_WIDTH))
}

/// 원본 `visualizeIndent`.
fn visualize_indent(text: &str) -> String {
    let indent_len = text.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    if indent_len == 0 {
        return replace_tabs(text);
    }
    let split = text.char_indices().nth(indent_len).map_or(text.len(), |(i, _)| i);
    let (indent, rest) = text.split_at(split);
    let tab_width = DEFAULT_TAB_WIDTH;
    let left = tab_width / 2;
    let right = tab_width.saturating_sub(left + 1);
    let tab_marker = format!("{DIM}{}→{}{DIM_OFF}", " ".repeat(left), " ".repeat(right));
    let mut visible = String::new();
    for ch in indent.chars() {
        if ch == '\t' {
            visible.push_str(&tab_marker);
        } else {
            visible.push_str(&format!("{DIM}·{DIM_OFF}"));
        }
    }
    format!("{visible}{}", replace_tabs(rest))
}

#[derive(Clone)]
struct ParsedLine {
    prefix: char,
    line_num: String,
    content: String,
}

fn canonical_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // JS `.`은 줄 끝 문자(\n \r \u2028 \u2029)와 맞지 않는다.
    RE.get_or_init(|| Regex::new(r"^([+\-\s])(\s*\d+)\|([^\n\r\x{2028}\x{2029}]*)$").unwrap())
}

fn legacy_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([+\-\s])(?:(\s*\d+)\s)?([^\n\r\x{2028}\x{2029}]*)$").unwrap())
}

/// 원본 `parseDiffLine`.
fn parse_diff_line(line: &str) -> Option<ParsedLine> {
    if let Some(c) = canonical_re().captures(line) {
        return Some(ParsedLine { prefix: c[1].chars().next().unwrap(), line_num: c[2].to_string(), content: c[3].to_string() });
    }
    let c = legacy_re().captures(line)?;
    Some(ParsedLine { prefix: c[1].chars().next().unwrap(), line_num: c.get(2).map_or(String::new(), |m| m.as_str().to_string()), content: c[3].to_string() })
}

fn leading_ws_len(v: &[u16]) -> usize {
    v.iter().take_while(|c| is_js_space(**c)).count()
}

fn is_whitespace_boundary(content: &[u16], index: usize) -> bool {
    index == 0 || index >= content.len() || is_js_space(content[index - 1]) || is_js_space(content[index])
}

fn snap_prefix(old: &[u16], new: &[u16], prefix: usize) -> usize {
    let mut s = prefix;
    while s > 0 && !(is_whitespace_boundary(old, s) && is_whitespace_boundary(new, s)) {
        s -= 1;
    }
    s
}

fn snap_end(content: &[u16], end: usize) -> usize {
    let mut s = end;
    while s < content.len() && !is_whitespace_boundary(content, s) {
        s += 1;
    }
    s
}

fn is_single_diff_words_replacement(old: &[u16], new: &[u16], prefix: usize, suffix: usize) -> bool {
    if prefix == 0 && suffix == 0 {
        return false;
    }
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    snap_prefix(old, new, prefix) == prefix && snap_end(old, old_end) == old_end && snap_end(new, new_end) == new_end
}

fn strip_ws_eq(a: &[u16], b: &[u16]) -> bool {
    let fa = a.iter().filter(|c| !is_js_space(**c));
    let fb = b.iter().filter(|c| !is_js_space(**c));
    fa.eq(fb)
}

fn render_single_span(old: &[u16], new: &[u16], theme: &Theme) -> Option<(String, String)> {
    let mut prefix = 0;
    let max_prefix = old.len().min(new.len());
    while prefix < max_prefix && old[prefix] == new[prefix] {
        prefix += 1;
        if prefix > LONG_LINE_FAST_PATH_LIMIT {
            return None;
        }
    }
    let mut suffix = 0;
    let max_suffix = max_prefix - prefix;
    while suffix < max_suffix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
        if prefix + suffix > LONG_LINE_FAST_PATH_LIMIT {
            return None;
        }
    }
    let old_middle = &old[prefix..old.len() - suffix];
    let new_middle = &new[prefix..new.len() - suffix];
    if old_middle.is_empty() || new_middle.is_empty() {
        return None;
    }
    if !is_single_diff_words_replacement(old, new, prefix, suffix) {
        return None;
    }
    let pre = from16(&old[..prefix]);
    let (old_ws, new_ws) = (leading_ws_len(old_middle), leading_ws_len(new_middle));
    Some((
        format!("{pre}{}{}{}", from16(&old_middle[..old_ws]), theme.inverse(&from16(&old_middle[old_ws..])), from16(&old[old.len() - suffix..])),
        format!("{pre}{}{}{}", from16(&new_middle[..new_ws]), theme.inverse(&from16(&new_middle[new_ws..])), from16(&new[new.len() - suffix..])),
    ))
}

fn render_intra_line_diff(old_content: &str, new_content: &str, theme: &Theme) -> (String, String) {
    let (old, new) = (u16s(old_content), u16s(new_content));
    if old == new {
        return (old_content.to_string(), new_content.to_string());
    }
    if old.len().min(new.len()) <= LONG_LINE_FAST_PATH_LIMIT
        && !strip_ws_eq(&old, &new)
        && let Some(r) = render_single_span(&old, &new, theme)
    {
        return r;
    }
    let mut removed_line = String::new();
    let mut added_line = String::new();
    let (mut first_removed, mut first_added) = (true, true);
    for part in diff_words_u16(&old, &new) {
        let value: &[u16] = &part.value;
        if part.removed {
            let mut value = value;
            if first_removed {
                let ws = leading_ws_len(value);
                removed_line.push_str(&from16(&value[..ws]));
                value = &value[ws..];
                first_removed = false;
            }
            if !value.is_empty() {
                removed_line.push_str(&theme.inverse(&from16(value)));
            }
        } else if part.added {
            let mut value = value;
            if first_added {
                let ws = leading_ws_len(value);
                added_line.push_str(&from16(&value[..ws]));
                value = &value[ws..];
                first_added = false;
            }
            if !value.is_empty() {
                added_line.push_str(&theme.inverse(&from16(value)));
            }
        } else {
            removed_line.push_str(&from16(value));
            added_line.push_str(&from16(value));
        }
    }
    (removed_line, added_line)
}

/// 원본 `highlightContextLines`: 맥락 줄 연속 구간을 한꺼번에 강조해 인덱스별로 돌려준다(언어를 모르면 비어 있다).
fn highlight_context_lines(parsed: &[Option<ParsedLine>], file_path: Option<&str>) -> std::collections::HashMap<usize, String> {
    let mut map = std::collections::HashMap::new();
    let lang = file_path.filter(|p| !p.is_empty()).and_then(get_language_from_path);
    let Some(lang) = lang else { return map };
    let mut idx: Vec<usize> = Vec::new();
    let mut contents: Vec<String> = Vec::new();
    let flush = |idx: &mut Vec<usize>, contents: &mut Vec<String>, map: &mut std::collections::HashMap<usize, String>| {
        if contents.is_empty() {
            return;
        }
        let highlighted = highlight_code(&contents.join("\n"), Some(lang));
        for (k, i) in idx.iter().enumerate() {
            map.insert(*i, highlighted.get(k).cloned().unwrap_or_else(|| contents[k].clone()));
        }
        idx.clear();
        contents.clear();
    };
    for (j, p) in parsed.iter().enumerate() {
        let is_collapse_marker = p.as_ref().is_some_and(|p| p.prefix == ' ' && (p.content == "..." || p.content == "…"));
        match p {
            Some(p) if p.prefix == ' ' && !is_collapse_marker => {
                idx.push(j);
                contents.push(p.content.clone());
            }
            _ => flush(&mut idx, &mut contents, &mut map),
        }
    }
    flush(&mut idx, &mut contents, &mut map);
    map
}

/// 원본 `renderDiff`.
pub fn render_diff(diff_text: &str, file_path: Option<&str>, theme: &Theme) -> String {
    let sanitized = sanitize_text(diff_text);
    let lines: Vec<&str> = sanitized.split('\n').collect();
    let parsed_lines: Vec<Option<ParsedLine>> = lines.iter().map(|l| parse_diff_line(l)).collect();
    let line_number_width = parsed_lines.iter().map(|p| p.as_ref().map_or(0, |p| crate::js::js_trim(&p.line_num).encode_utf16().count())).max().unwrap_or(0);
    let context_highlights = highlight_context_lines(&parsed_lines, file_path);
    let mut prev_line_num = String::new();
    let mut result: Vec<String> = Vec::new();

    let format_line = |prefix: char, line_num: &str, content: &str, prev: &mut String| -> String {
        let trimmed = crate::js::js_trim(line_num);
        if trimmed.is_empty() {
            prev.clear();
            return format!("{prefix}{content}");
        }
        let display = if trimmed == prev.as_str() { "" } else { trimmed };
        *prev = trimmed.to_string();
        format_code_frame_line(&prefix.to_string(), display, content, line_number_width)
    };

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let Some(parsed) = parsed_lines[i].clone() else {
            prev_line_num.clear();
            result.push(theme.fg(ThemeColor::ToolDiffContext, &replace_tabs(line)));
            i += 1;
            continue;
        };
        match parsed.prefix {
            '-' => {
                let mut removed: Vec<(String, String)> = Vec::new();
                while i < lines.len() {
                    match &parsed_lines[i] {
                        Some(p) if p.prefix == '-' => removed.push((p.line_num.clone(), p.content.clone())),
                        _ => break,
                    }
                    i += 1;
                }
                let mut added: Vec<(String, String)> = Vec::new();
                while i < lines.len() {
                    match &parsed_lines[i] {
                        Some(p) if p.prefix == '+' => added.push((p.line_num.clone(), p.content.clone())),
                        _ => break,
                    }
                    i += 1;
                }
                if removed.len() == 1 && added.len() == 1 {
                    let (rl, al) = render_intra_line_diff(&replace_tabs(&removed[0].1), &replace_tabs(&added[0].1), theme);
                    result.push(theme.fg(ThemeColor::ToolDiffRemoved, &format_line('-', &removed[0].0, &visualize_indent(&rl), &mut prev_line_num)));
                    result.push(theme.fg(ThemeColor::ToolDiffAdded, &format_line('+', &added[0].0, &visualize_indent(&al), &mut prev_line_num)));
                } else {
                    for (n, c) in &removed {
                        result.push(theme.fg(ThemeColor::ToolDiffRemoved, &format_line('-', n, &visualize_indent(c), &mut prev_line_num)));
                    }
                    for (n, c) in &added {
                        result.push(theme.fg(ThemeColor::ToolDiffAdded, &format_line('+', n, &visualize_indent(c), &mut prev_line_num)));
                    }
                }
            }
            '+' => {
                result.push(theme.fg(ThemeColor::ToolDiffAdded, &format_line('+', &parsed.line_num, &visualize_indent(&parsed.content), &mut prev_line_num)));
                i += 1;
            }
            _ => {
                let content = match context_highlights.get(&i) {
                    Some(h) => replace_tabs(h),
                    None => visualize_indent(&parsed.content),
                };
                result.push(theme.fg(ThemeColor::ToolDiffContext, &format_line(' ', &parsed.line_num, &content, &mut prev_line_num)));
                i += 1;
            }
        }
    }
    result.join("\n")
}

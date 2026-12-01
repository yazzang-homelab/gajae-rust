//! JSON 트리 렌더(원본 `tools/json-tree.ts`): 도구 인자·결과를 접힌/펼친 트리 줄로 그린다.

use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{truncate_to_width, visible_width};
use serde_json::Value;

use crate::js::js_num_to_string;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

pub const JSON_TREE_MAX_DEPTH_COLLAPSED: usize = 2;
pub const JSON_TREE_MAX_DEPTH_EXPANDED: usize = 6;
pub const JSON_TREE_MAX_LINES_COLLAPSED: usize = 6;
pub const JSON_TREE_MAX_LINES_EXPANDED: usize = 200;
pub const JSON_TREE_SCALAR_LEN_COLLAPSED: usize = 60;
pub const JSON_TREE_SCALAR_LEN_EXPANDED: usize = 2000;

/// 원본 `INTENT_FIELD`.
pub const INTENT_FIELD: &str = "_i";

fn is_hidden_arg_key(k: &str) -> bool {
    k == INTENT_FIELD || k == "__partialJson"
}

fn number_to_string(n: &serde_json::Number) -> String {
    match n.as_f64() {
        Some(f) => js_num_to_string(f),
        None => n.to_string(),
    }
}

/// 원본 `formatScalar`.
pub fn format_scalar(value: &Value, max_len: usize) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n),
        Value::String(s) => {
            let escaped = s.replace('\n', "\\n").replace('\t', "\\t");
            format!("\"{}\"", truncate_to_width(&escaped, max_len, Ellipsis::Unicode, false))
        }
        Value::Array(a) => format!("[{} items]", a.len()),
        Value::Object(o) => format!("{{{} keys}}", o.len()),
    }
}

/// 원본 `formatArgsInline`.
pub fn format_args_inline(args: &serde_json::Map<String, Value>, max_width: usize) -> String {
    const SEP: &str = ", ";
    const MORE: &str = "…";
    let (sep_w, more_w) = (visible_width(SEP) as i64, visible_width(MORE) as i64);
    let mut result = String::new();
    let mut width: i64 = 0;
    for (key, value) in args {
        if is_hidden_arg_key(key) {
            continue;
        }
        let sep = if width > 0 { SEP } else { "" };
        let sep_width = if width > 0 { sep_w } else { 0 };
        let current = width + sep_width;
        let cap = max_width as i64 - current - more_w;
        if cap <= 0 {
            return format!("{result}{MORE}");
        }
        let value_max_len = (max_width as i64 - current).min(24);
        let value_str = format_scalar(value, value_max_len.max(0) as usize);
        let piece = format!("{key}={value_str}");
        let piece_w = visible_width(&piece) as i64;
        if piece_w > cap {
            return format!("{result}{sep}{}", truncate_to_width(&piece, cap as usize, Ellipsis::Unicode, false));
        }
        result.push_str(sep);
        result.push_str(&piece);
        width = current + piece_w;
    }
    result
}

fn build_tree_prefix(theme: &Theme, ancestors: &[bool]) -> String {
    ancestors.iter().map(|has_next| if *has_next { format!("{}  ", theme.tree().vertical) } else { "   ".to_string() }).collect()
}

fn split_by_display_width(value: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(1);
    let mut fragments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for ch in value.chars() {
        let char_width = visible_width(&ch.to_string()).max(1);
        if !current.is_empty() && current_width + char_width > width {
            fragments.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push(ch);
        current_width += char_width;
    }
    if !current.is_empty() || fragments.is_empty() {
        fragments.push(current);
    }
    fragments
}

pub struct JsonTree {
    pub lines: Vec<String>,
    pub truncated: bool,
}

struct Ctx<'a> {
    theme: &'a Theme,
    max_depth: usize,
    max_lines: usize,
    max_scalar_len: usize,
    lines: Vec<String>,
    truncated: bool,
    icon_object: String,
    icon_array: String,
    icon_scalar: String,
}

impl Ctx<'_> {
    fn push_line(&mut self, line: String) -> bool {
        if self.lines.len() >= self.max_lines {
            self.truncated = true;
            return false;
        }
        self.lines.push(line);
        true
    }

    fn render_node(&mut self, val: &Value, key: Option<&str>, ancestors: &mut Vec<bool>, is_last: bool, depth: usize) {
        if self.lines.len() >= self.max_lines {
            self.truncated = true;
            return;
        }
        let theme = self.theme;
        let connector = if is_last { theme.tree().last } else { theme.tree().branch };
        let prefix = format!("{}{} ", build_tree_prefix(theme, ancestors), theme.fg(ThemeColor::Dim, connector));
        ancestors.push(!is_last);
        self.render_inner(val, key, ancestors, &prefix, depth);
        ancestors.pop();
    }

    fn render_inner(&mut self, val: &Value, key: Option<&str>, ancestors: &mut Vec<bool>, prefix: &str, depth: usize) {
        let theme = self.theme;
        match val {
            Value::Array(arr) => {
                let header = match key.filter(|k| !k.is_empty()) {
                    Some(k) => theme.fg(ThemeColor::Muted, k),
                    None => theme.fg(ThemeColor::Muted, "array"),
                };
                self.push_line(format!("{prefix}{} {header}", self.icon_array));
                let tail = |s: &str| format!("{}{} {}", build_tree_prefix(theme, ancestors), theme.fg(ThemeColor::Dim, theme.tree().last), theme.fg(ThemeColor::Dim, s));
                if arr.is_empty() {
                    let l = tail("[]");
                    self.push_line(l);
                    return;
                }
                if depth >= self.max_depth {
                    let l = tail("…");
                    self.push_line(l);
                    return;
                }
                for (i, item) in arr.iter().enumerate() {
                    self.render_node(item, Some(&format!("[{i}]")), ancestors, i == arr.len() - 1, depth + 1);
                    if self.lines.len() >= self.max_lines {
                        self.truncated = true;
                        return;
                    }
                }
            }
            Value::Object(map) => {
                let header = match key.filter(|k| !k.is_empty()) {
                    Some(k) => theme.fg(ThemeColor::Muted, k),
                    None => theme.fg(ThemeColor::Muted, "object"),
                };
                self.push_line(format!("{prefix}{} {header}", self.icon_object));
                let tail = |s: &str| format!("{}{} {}", build_tree_prefix(theme, ancestors), theme.fg(ThemeColor::Dim, theme.tree().last), theme.fg(ThemeColor::Dim, s));
                if depth >= self.max_depth {
                    let l = tail("…");
                    self.push_line(l);
                    return;
                }
                if map.is_empty() {
                    let l = tail("{}");
                    self.push_line(l);
                    return;
                }
                let n = map.len();
                for (i, (k, child)) in map.iter().enumerate() {
                    self.render_node(child, Some(k), ancestors, i == n - 1, depth + 1);
                    if self.lines.len() >= self.max_lines {
                        self.truncated = true;
                        return;
                    }
                }
            }
            scalar => {
                let label = match key.filter(|k| !k.is_empty()) {
                    Some(k) => theme.fg(ThemeColor::Muted, k),
                    None => theme.fg(ThemeColor::Muted, "value"),
                };
                if let Value::String(s) = scalar {
                    let escaped = s.replace('\n', "\\n").replace('\t', "\\t");
                    let marker = "…";
                    let first_width = self.max_scalar_len.saturating_sub(2).max(1);
                    let cont_width = (self.max_scalar_len as i64 - visible_width(marker) as i64 - 1).max(1) as usize;
                    let first_fragments = split_by_display_width(&escaped, first_width);
                    let first = first_fragments[0].clone();
                    let remainder: String = first_fragments[1..].concat();
                    let mut fragments = vec![first];
                    if !remainder.is_empty() {
                        fragments.extend(split_by_display_width(&remainder, cont_width));
                    }
                    let line_budget = self.max_lines.saturating_sub(self.lines.len()).max(1);
                    let visible_count = fragments.len().min(line_budget);
                    let continue_prefix = build_tree_prefix(theme, ancestors);
                    let is_string_truncated = visible_count < fragments.len();
                    for (i, frag) in fragments.iter().enumerate().take(visible_count) {
                        let is_first = i == 0;
                        let is_final_visible = i == visible_count - 1;
                        let suffix = if is_string_truncated && is_final_visible { format!("{marker}\"") } else if is_final_visible { "\"".to_string() } else { String::new() };
                        let rendered = if is_first { format!("\"{frag}{suffix}") } else { format!("↳ {frag}{suffix}") };
                        let line = if is_first { format!("{prefix}{} {label}: {}", self.icon_scalar, theme.fg(ThemeColor::Dim, &rendered)) } else { format!("{continue_prefix}   {}", theme.fg(ThemeColor::Dim, &rendered)) };
                        if !self.push_line(line) {
                            break;
                        }
                    }
                    if is_string_truncated {
                        self.truncated = true;
                    }
                    return;
                }
                let sc = format_scalar(scalar, self.max_scalar_len);
                self.push_line(format!("{prefix}{} {label}: {}", self.icon_scalar, theme.fg(ThemeColor::Dim, &sc)));
            }
        }
    }
}

/// 원본 `renderJsonTreeLines`.
pub fn render_json_tree_lines(value: &Value, theme: &Theme, max_depth: usize, max_lines: usize, max_scalar_len: usize) -> JsonTree {
    let mut c = Ctx {
        theme,
        max_depth,
        max_lines,
        max_scalar_len,
        lines: Vec::new(),
        truncated: false,
        icon_object: theme.styled_symbol("icon.folder", ThemeColor::Muted),
        icon_array: theme.styled_symbol("icon.package", ThemeColor::Muted),
        icon_scalar: theme.styled_symbol("icon.file", ThemeColor::Muted),
    };
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if is_hidden_arg_key(k) {
                    continue;
                }
                c.render_node(v, Some(k), &mut Vec::new(), true, 1);
                if c.lines.len() >= c.max_lines {
                    c.truncated = true;
                    break;
                }
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                c.render_node(v, Some(&format!("[{i}]")), &mut Vec::new(), i == arr.len() - 1, 1);
                if c.lines.len() >= c.max_lines {
                    c.truncated = true;
                    break;
                }
            }
        }
        other => c.render_node(other, None, &mut Vec::new(), true, 0),
    }
    JsonTree { lines: c.lines, truncated: c.truncated }
}

//! 대화 기록 살펴보기 오버레이(원본 `modes/components/transcript-viewer-overlay.ts`)와 도구 항목 표시
//! (`tool-transcript-format.ts`·`ansi-display-validator.ts`).
//!
//! 항목은 호출하는 쪽이 세션 메시지에서 만들어 [`TranscriptViewerOverlay::set_entries`]로 넘긴다(원본 `getEntries`).
//! 원본의 배치 캐시(`#layoutCache`)는 성능용이라 두지 않고 매번 다시 그린다.

use std::collections::HashSet;

use gjc_tui::component::Component;
use gjc_tui::components::Markdown;
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{truncate_to_width, wrap_text_with_ansi};
use serde_json::{Map, Value};

use super::dynamic_border::DynamicBorder;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;
use crate::tool_render::diff::render_diff;
use crate::tool_render::json_tree::render_json_tree_lines;
use crate::tool_render::tui_blocks::{StatusLineOptions, render_status_line};

const INDENT: &str = "    ";
const PAGE_SIZE: usize = 15;
const PREVIEW_LINES: usize = 4;
const DEFAULT_FOOTER: &str = "j/k:select  Space:expand  Enter:fullscreen  y:copy  Y:metadata  r:raw  g/G:top/bottom  Esc:close";

const MAX_TOOL_ARGS_CHARS: usize = 500;
const TOOL_RESULT_MAX_EXPANDED_LINES: usize = 100;
const INPUT_MAX_SOURCE_BYTES: usize = 1_048_576;
const INPUT_MAX_SOURCE_LINES: usize = 50_000;
const INPUT_MAX_SCALAR_LEN: usize = 8_192;
const INPUT_MAX_JSON_DEPTH: usize = 32;
const INPUT_MAX_JSON_NODES: usize = 20_000;

/// 도구 항목의 표시 재료(원본 `ToolTranscriptRenderDescriptor`; 표시용으로 씻은 값).
#[derive(Clone, Debug)]
pub struct ToolDescriptor {
    pub name: String,
    pub args: Map<String, Value>,
    pub intent: Option<String>,
    pub result_content: String,
    pub details_data: Option<Value>,
    pub is_error: bool,
    pub has_result: bool,
    pub input_truncated: bool,
}

impl ToolDescriptor {
    /// 원본 `createToolTranscriptRenderDescriptor`: 값을 씻고 예산을 넘는 인자·상세는 비운다.
    pub fn new(name: &str, args: &Value, intent: Option<&str>, result_content: &str, details_data: Option<&Value>, is_error: bool, has_result: bool) -> Self {
        let args_truncated = exceeds_structured(Some(args));
        let details_truncated = exceeds_structured(details_data);
        let args = if args_truncated { Map::new() } else { sanitize_value(args).as_object().cloned().unwrap_or_default() };
        Self {
            name: sanitize(name),
            args,
            intent: intent.map(sanitize),
            result_content: sanitize(result_content),
            details_data: if details_truncated { None } else { details_data.map(sanitize_value) },
            is_error,
            has_result,
            input_truncated: args_truncated || details_truncated,
        }
    }
}

/// 살펴보기 항목 하나(원본 `TranscriptViewerEntry`).
#[derive(Clone, Debug)]
pub struct TranscriptEntry {
    pub id: String,
    pub kind: String,
    pub label: String,
    /// 원본 `payload.text`(복사·raw 보기 원문).
    pub text: String,
    /// 원본 `payload.metadata`(`Y` 복사).
    pub metadata: Value,
    pub copyable: bool,
    pub foldable: bool,
    pub raw_viewable: bool,
    pub tool: Option<ToolDescriptor>,
}

impl TranscriptEntry {
    /// 원본 `getDisplayText`: 도구는 접으면 호출만, 펼치면 결과까지. 그 밖에는 원문 그대로.
    fn display_text(&self, expanded: bool) -> String {
        match &self.tool {
            Some(t) => tool_display_text(t, expanded),
            None => self.text.clone(),
        }
    }
}

pub struct TranscriptViewerOptions {
    pub on_close: Box<dyn FnMut()>,
    pub copy_to_clipboard: Box<dyn FnMut(String)>,
    pub request_render: Box<dyn FnMut()>,
    /// 원본 `process.stdout.rows || 40`.
    pub terminal_rows: Box<dyn Fn() -> usize>,
}

struct RenderedEntry {
    line_start: usize,
    line_count: usize,
}

/// 원본 `TranscriptViewerOverlay`(제목 `Transcript`, Enter는 전체 화면).
pub struct TranscriptViewerOverlay {
    options: TranscriptViewerOptions,
    entries: Vec<TranscriptEntry>,
    rendered: Vec<RenderedEntry>,
    expanded: HashSet<String>,
    raw: HashSet<String>,
    selected: usize,
    scroll_offset: isize,
    viewport_height: usize,
    /// 첫 대화 줄 앞의 줄 수 + 1(원본 `#contentOrigin`: 테두리·머리말·테두리). 마우스 누름을 내용 줄로 바꾸는 데 쓴다.
    content_origin: usize,
    lines: Vec<String>,
    fullscreen: bool,
    width: usize,
    initialized: bool,
}

impl TranscriptViewerOverlay {
    pub fn new(entries: Vec<TranscriptEntry>, options: TranscriptViewerOptions) -> Self {
        let mut v = Self {
            options,
            entries: Vec::new(),
            rendered: Vec::new(),
            expanded: HashSet::new(),
            raw: HashSet::new(),
            selected: 0,
            scroll_offset: 0,
            viewport_height: 20,
            content_origin: 3,
            lines: Vec::new(),
            fullscreen: false,
            width: 80,
            initialized: false,
        };
        v.set_entries(entries);
        v
    }

    fn selected_id(&self) -> Option<&str> {
        self.entries.get(self.selected).map(|e| e.id.as_str())
    }

    /// 원본 `refresh`: 고른 항목을 id로 다시 찾고, 없으면 같은 자리(끝을 넘지 않게)를 고른다.
    pub fn set_entries(&mut self, entries: Vec<TranscriptEntry>) {
        let previous = self.selected_id().map(str::to_string);
        let previous_position = self.selected;
        self.entries = entries;
        let found = previous.and_then(|id| self.entries.iter().position(|e| e.id == id));
        self.selected = found.unwrap_or_else(|| previous_position.min(self.entries.len().saturating_sub(1)));
        self.initialized = true;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let mut lines = Vec::new();
        self.rendered.clear();
        let content_width = self.width.saturating_sub(INDENT.len() + 1).max(1);
        let range = if self.fullscreen { self.selected..(self.selected + 1).min(self.entries.len()) } else { 0..self.entries.len() };
        for i in range {
            let start = lines.len();
            let entry_lines = self.entry_lines(i, content_width);
            let count = entry_lines.len();
            lines.extend(entry_lines);
            self.rendered.push(RenderedEntry { line_start: start, line_count: count });
        }
        self.lines = if lines.is_empty() { vec![theme().fg(ThemeColor::Dim, "No transcript entries yet.")] } else { lines };
    }

    fn entry_lines(&self, index: usize, content_width: usize) -> Vec<String> {
        let t = theme();
        let entry = &self.entries[index];
        let selected = index == self.selected;
        let expanded = self.fullscreen || self.expanded.contains(&entry.id);
        let raw = self.raw.contains(&entry.id);
        let mut lines = vec![String::new()];
        let marker = if selected { t.fg(ThemeColor::Accent, "▶") } else { " ".to_string() };
        lines.push(format!("{marker} {}", t.fg(ThemeColor::Muted, &format!("[{}]", sanitize(&entry.label)))));
        if let (false, true, true, Some(tool)) = (raw, expanded, selected, &entry.tool) {
            for line in render_tool_display_lines(tool, content_width, &t) {
                lines.push(format!("{INDENT}{line}"));
            }
            return lines;
        }
        let source = if raw { entry.text.clone() } else { entry.display_text(expanded) };
        let text = sanitize(source.trim());
        if raw {
            for line in text.split('\n') {
                for wrapped in wrap_text_with_ansi(line, content_width) {
                    lines.push(format!("{INDENT}{wrapped}"));
                }
            }
        } else if expanded {
            let md = Markdown::new(&text, 0, 0, get_markdown_theme(), None, 2).render(content_width);
            lines.extend(md.into_iter().map(|l| format!("{INDENT}{}", l.trim_end())));
        } else {
            let all: Vec<&str> = text.split('\n').collect();
            for line in all.iter().take(PREVIEW_LINES) {
                lines.push(format!("{INDENT}{}", truncate_to_width(line, content_width, Ellipsis::Unicode, false)));
            }
            if all.len() > PREVIEW_LINES {
                lines.push(format!("{INDENT}{}", t.fg(ThemeColor::Dim, "... more (Space)")));
            }
        }
        lines
    }

    fn request_render(&mut self) {
        (self.options.request_render)();
    }

    fn scroll(&mut self, data: &str) {
        if data == "j" || matches_key(data, "down") || matches_key(data, "pageDown") {
            self.scroll_offset += PAGE_SIZE as isize;
        }
        if data == "k" || matches_key(data, "up") || matches_key(data, "pageUp") {
            self.scroll_offset -= PAGE_SIZE as isize;
        }
        self.request_render();
    }

    fn move_by(&mut self, delta: isize) {
        let last = self.entries.len().saturating_sub(1) as isize;
        self.selected = (self.selected as isize + delta).min(last).max(0) as usize;
        self.rebuild();
        if let Some(entry) = self.rendered.get(self.selected) {
            let (start, count) = (entry.line_start as isize, entry.line_count as isize);
            let bottom = start + count;
            let vh = self.viewport_height as isize;
            if count >= vh {
                if self.scroll_offset + vh <= start {
                    self.scroll_offset = (start - 1).max(0);
                } else if self.scroll_offset >= bottom {
                    self.scroll_offset = (bottom - vh).max(0);
                }
            } else {
                if start < self.scroll_offset {
                    self.scroll_offset = (start - 1).max(0);
                }
                if bottom > self.scroll_offset + vh {
                    self.scroll_offset = (bottom - vh + 1).max(0);
                }
            }
        }
        self.request_render();
    }

    fn page(&mut self, direction: isize) {
        let last = self.entries.len().saturating_sub(1) as isize;
        self.selected = (self.selected as isize + direction * 5).min(last).max(0) as usize;
        self.rebuild();
        self.scroll_offset += direction * PAGE_SIZE as isize;
        self.request_render();
    }

    fn toggle_expand(&mut self) {
        let Some(entry) = self.entries.get(self.selected) else { return };
        if !entry.foldable {
            return;
        }
        let id = entry.id.clone();
        let expanding = !self.expanded.contains(&id);
        if expanding {
            self.expanded.insert(id);
        } else {
            self.expanded.remove(&id);
        }
        self.rebuild();
        if expanding {
            self.scroll_offset = self.rendered.get(self.selected).map_or(0, |e| e.line_start as isize);
        }
        self.request_render();
    }

    fn copy(&mut self, metadata: bool) {
        let Some(entry) = self.entries.get(self.selected) else { return };
        if !entry.copyable {
            return;
        }
        let text = if metadata { serde_json::to_string_pretty(&entry.metadata).unwrap_or_default() } else { entry.text.clone() };
        (self.options.copy_to_clipboard)(text);
    }
}

impl Component for TranscriptViewerOverlay {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let width = width.max(1);
        if width != self.width {
            self.width = width;
            self.rebuild();
        }
        let header = if self.fullscreen { vec![t.fg(ThemeColor::Accent, "Transcript block")] } else { vec![t.fg(ThemeColor::Accent, "Transcript")] };
        let footer: Vec<String> = if self.fullscreen {
            vec![t.fg(ThemeColor::Dim, "Esc:back  j/k:scroll  PgUp/PgDn:page")]
        } else {
            let range = if self.lines.len() > self.viewport_height {
                let first = self.scroll_offset + 1;
                let last = (self.scroll_offset as usize + self.viewport_height).min(self.lines.len());
                t.fg(ThemeColor::Dim, &format!("[{first}-{last}/{}]", self.lines.len()))
            } else {
                String::new()
            };
            [range, t.fg(ThemeColor::Dim, DEFAULT_FOOTER)].into_iter().filter(|s| !s.is_empty()).collect()
        };
        let rows = (self.options.terminal_rows)();
        let rows = if rows == 0 { 40 } else { rows };
        self.viewport_height = rows.saturating_sub(header.len() + footer.len() + 5).max(5);
        let max_scroll = self.lines.len().saturating_sub(self.viewport_height) as isize;
        self.scroll_offset = self.scroll_offset.min(max_scroll).max(0);
        let start = self.scroll_offset as usize;
        let visible: Vec<String> = self.lines.iter().skip(start).take(self.viewport_height).cloned().collect();
        self.content_origin = header.len() + 2;
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(header.iter().map(|l| format!(" {l}")));
        out.extend(DynamicBorder::new(None).render(width));
        out.extend(visible.iter().map(|l| format!(" {l}")));
        for _ in visible.len()..self.viewport_height {
            out.push(String::new());
        }
        out.push(String::new());
        out.extend(footer.iter().map(|l| format!(" {l}")));
        out.extend(DynamicBorder::new(None).render(width));
        out.into_iter().map(|l| truncate_to_width(&l, width, Ellipsis::Unicode, false)).collect()
    }

    /// 원본 `handleMouse`: 누른 줄이 속한 항목을 고른다(전체 화면 블록 보기에서는 무시).
    fn handle_mouse(&mut self, event: &gjc_tui::mouse::MouseEvent) {
        if event.kind != gjc_tui::mouse::MouseKind::Click || self.fullscreen {
            return;
        }
        let content_line = self.scroll_offset + event.local_y.unwrap_or(event.y) as isize - self.content_origin as isize;
        let Some(index) = self.rendered.iter().position(|e| content_line >= e.line_start as isize && content_line < (e.line_start + e.line_count) as isize) else { return };
        self.selected = index;
        self.move_by(0);
        self.request_render();
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if matches_key(data, "escape") {
            if self.fullscreen {
                self.fullscreen = false;
                self.scroll_offset = 0;
                self.rebuild();
                self.request_render();
            } else {
                (self.options.on_close)();
            }
            return true;
        }
        if self.fullscreen {
            self.scroll(data);
            return true;
        }
        let count = self.entries.len();
        if data == "j" || matches_key(data, "down") {
            self.move_by(1);
        } else if data == "k" || matches_key(data, "up") {
            self.move_by(-1);
        } else if matches_key(data, "pageDown") {
            self.page(1);
        } else if matches_key(data, "pageUp") {
            self.page(-1);
        } else if data == "g" {
            self.selected = 0;
            self.rebuild();
            self.scroll_offset = 0;
            self.request_render();
        } else if data == "G" {
            self.selected = count.saturating_sub(1);
            self.rebuild();
            self.scroll_offset = self.lines.len() as isize;
            self.request_render();
        } else if data == " " {
            self.toggle_expand();
        } else if matches_key(data, "enter") || data == "\r" {
            self.fullscreen = true;
            self.scroll_offset = 0;
            self.rebuild();
            self.request_render();
        } else if data == "y" {
            self.copy(false);
        } else if data == "Y" {
            self.copy(true);
        } else if data == "r"
            && let Some(entry) = self.entries.get(self.selected)
            && entry.raw_viewable
        {
            let id = entry.id.clone();
            if !self.raw.remove(&id) {
                self.raw.insert(id);
            }
            self.rebuild();
            self.request_render();
        }
        true
    }

    fn invalidate(&mut self) {
        self.rebuild();
    }

    fn name(&self) -> &'static str {
        "TranscriptViewerOverlay"
    }

    fn is_focusable(&self) -> bool {
        true
    }
}

fn sanitize(text: &str) -> String {
    gjc_core::sanitize::sanitize_text(text)
}

fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize(s)),
        Value::Array(a) => Value::Array(a.iter().map(sanitize_value).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (sanitize(k), sanitize_value(v))).collect()),
        other => other.clone(),
    }
}

/// 원본 `exceedsStructuredInputBudget`: 노드 수·깊이·문자열 길이·누적 바이트.
fn exceeds_structured(value: Option<&Value>) -> bool {
    fn visit(item: &Value, depth: usize, nodes: &mut usize, bytes: &mut usize) -> bool {
        *nodes += 1;
        if *nodes > INPUT_MAX_JSON_NODES || depth > INPUT_MAX_JSON_DEPTH {
            return true;
        }
        match item {
            Value::String(s) => {
                *bytes += s.len();
                s.encode_utf16().count() > INPUT_MAX_SCALAR_LEN || *bytes > INPUT_MAX_SOURCE_BYTES
            }
            Value::Array(a) => a.iter().any(|c| visit(c, depth + 1, nodes, bytes)),
            Value::Object(o) => o.values().any(|c| visit(c, depth + 1, nodes, bytes)),
            _ => false,
        }
    }
    let Some(value) = value else { return false };
    visit(value, 0, &mut 0, &mut 0)
}

fn exceeds_scalar(value: Option<&str>) -> bool {
    value.is_some_and(|s| s.encode_utf16().count() > INPUT_MAX_SCALAR_LEN)
}

fn exceeds_result_budget(value: &str) -> bool {
    value.len() > INPUT_MAX_SOURCE_BYTES || value.matches('\n').count() > INPUT_MAX_SOURCE_LINES
}

/// 원본 `formatToolArgs`.
fn format_tool_args(name: &str, args: &Map<String, Value>) -> String {
    let as_text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    match name {
        "read" | "write" | "edit" => args.get("path").filter(|v| js_truthy(v)).map(|p| format!("path: {}", as_text(p))).unwrap_or_default(),
        "bash" => args.get("command").and_then(Value::as_str).map(|c| c.replace('\t', "    ")).unwrap_or_default(),
        "search" => {
            let pattern = args.get("pattern").filter(|v| js_truthy(v)).map(|p| format!("pattern: {}", as_text(p))).unwrap_or_default();
            let paths = args
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| format!("paths: {}", a.iter().map(|v| match v {
                    Value::Null => String::new(),
                    other => as_text(other),
                }).collect::<Vec<_>>().join(", ")))
                .unwrap_or_default();
            [pattern, paths].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
        }
        _ => {
            let joined = args.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| format!("{k}: {}", as_text(v))).collect::<Vec<_>>().join(", ");
            js_slice_units(&joined, MAX_TOOL_ARGS_CHARS)
        }
    }
}

fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// JS `slice(0, n)`(UTF-16 단위). 대리쌍 한가운데에서 끊기면 그 글자를 뺀다.
fn js_slice_units(s: &str, n: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in s.chars() {
        units += c.len_utf16();
        if units > n {
            break;
        }
        out.push(c);
    }
    out
}

fn compose_tool_call(t: &ToolDescriptor) -> String {
    [format_tool_args(&t.name, &t.args), t.intent.clone().unwrap_or_default()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
}

fn compose_tool_result(t: &ToolDescriptor) -> String {
    let text = t.result_content.trim();
    if !t.has_result {
        "⏳ pending".to_string()
    } else if t.is_error {
        format!("✗ {}", if text.is_empty() { "Error" } else { text })
    } else if text.is_empty() {
        "✓ done".to_string()
    } else {
        text.to_string()
    }
}

/// 원본 `composeToolText`(세션 항목의 복사 원문).
pub fn compose_tool_text(t: &ToolDescriptor) -> String {
    [compose_tool_call(t), compose_tool_result(t)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
}

/// 원본 `expandedToolResult`: 100줄까지 두고 나머지는 줄 수만 적는다.
fn expanded_tool_result(result: &str) -> String {
    let line_count = result.matches('\n').count() + 1;
    if line_count <= TOOL_RESULT_MAX_EXPANDED_LINES {
        return result.to_string();
    }
    let prefix: Vec<&str> = result.split('\n').take(TOOL_RESULT_MAX_EXPANDED_LINES).collect();
    format!("{}\n... {} more lines", prefix.join("\n"), line_count - TOOL_RESULT_MAX_EXPANDED_LINES)
}

fn tool_display_text(t: &ToolDescriptor, expanded: bool) -> String {
    let call = compose_tool_call(t);
    if !expanded {
        return call;
    }
    [call, expanded_tool_result(&compose_tool_result(t))].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
}

/// 원본 `boundedPlainResult`: 1 MiB·5만 줄까지.
fn bounded_plain_result(text: &str) -> String {
    let mut end = text.len().min(INPUT_MAX_SOURCE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let bounded = &text[..end];
    let mut line_count = 1;
    for (i, b) in bounded.bytes().enumerate() {
        if b != b'\n' {
            continue;
        }
        if line_count == INPUT_MAX_SOURCE_LINES {
            return bounded[..i].to_string();
        }
        line_count += 1;
    }
    bounded.to_string()
}

struct Sections {
    call_lines: Vec<String>,
    status_lines: Vec<String>,
    result_text: String,
}

fn status_line(t: &ToolDescriptor, theme: &Theme) -> String {
    let title = if !t.has_result {
        "⏳ pending".to_string()
    } else if t.is_error {
        let first = t.result_content.split('\n').next().unwrap_or("").trim();
        format!("✗ {}", if first.is_empty() { "Error" } else { first })
    } else {
        "✓ done".to_string()
    };
    let color = if t.is_error {
        ThemeColor::Error
    } else if t.has_result {
        ThemeColor::Success
    } else {
        ThemeColor::Warning
    };
    render_status_line(&StatusLineOptions { title, title_color: Some(color), ..Default::default() }, theme)
}

fn extract_diff(value: Option<&Value>) -> Option<String> {
    let record = value?.as_object()?;
    if let Some(d) = record.get("diff").and_then(Value::as_str) {
        return Some(d.to_string());
    }
    let items = record.get("perFileResults")?.as_array()?;
    Some(items.iter().filter_map(|i| i.get("diff").and_then(Value::as_str)).filter(|d| !d.is_empty()).collect::<Vec<_>>().join("\n"))
}

fn rich_sections(t: &ToolDescriptor, theme: &Theme) -> Sections {
    let mut call_lines = vec![theme.fg(ThemeColor::Accent, &t.name)];
    call_lines.extend(compose_tool_call(t).split('\n').filter(|l| !l.is_empty()).map(str::to_string));
    let mut sections = Sections { call_lines, status_lines: vec![status_line(t, theme)], result_text: bounded_plain_result(&t.result_content) };
    let diff = extract_diff(t.details_data.as_ref());
    if matches!(t.name.as_str(), "edit" | "write" | "apply_patch")
        && let Some(diff) = diff.filter(|d| !d.is_empty())
    {
        let path = t.details_data.as_ref().and_then(|d| d.get("path")).and_then(Value::as_str);
        sections.result_text = render_diff(&diff, path, theme);
    } else if let Some(details) = t.details_data.as_ref().filter(|d| d.is_object() || d.is_array()) {
        sections.result_text = render_json_tree_lines(details, theme, INPUT_MAX_JSON_DEPTH, TOOL_RESULT_MAX_EXPANDED_LINES * 2, INPUT_MAX_SCALAR_LEN).lines.join("\n");
    }
    sections
}

fn truncated_plain_sections(t: &ToolDescriptor) -> Sections {
    let mut call_lines = vec![t.name.clone()];
    call_lines.extend(compose_tool_call(t).split('\n').filter(|l| !l.is_empty()).map(str::to_string));
    let status = if !t.has_result {
        "⏳ pending"
    } else if t.is_error {
        "✗ Error"
    } else {
        "✓ done"
    };
    Sections {
        call_lines,
        status_lines: vec![status.to_string()],
        result_text: format!("... input truncated for rendering (press r for raw)\n{}", bounded_plain_result(&t.result_content)),
    }
}

/// 원본 `renderToolDisplayLines`: 펼친 도구 항목의 줄(호출·상태·결과, 결과만 100줄 상한).
fn render_tool_display_lines(descriptor: &ToolDescriptor, content_width: usize, theme: &Theme) -> Vec<String> {
    let over_budget = descriptor.input_truncated
        || exceeds_result_budget(&descriptor.result_content)
        || exceeds_structured(Some(&Value::Object(descriptor.args.clone())))
        || exceeds_scalar(descriptor.intent.as_deref())
        || exceeds_structured(descriptor.details_data.as_ref());
    let sections = if over_budget {
        let mut bounded = descriptor.clone();
        bounded.name = js_slice_units(&bounded.name, 256);
        if exceeds_structured(Some(&Value::Object(bounded.args.clone()))) {
            bounded.args = Map::new();
        }
        if exceeds_scalar(bounded.intent.as_deref()) {
            bounded.intent = None;
        }
        bounded.result_content = bounded_plain_result(&bounded.result_content);
        bounded.details_data = None;
        truncated_plain_sections(&bounded)
    } else {
        rich_sections(descriptor, theme)
    };
    let width = content_width.max(1);
    let wrap = |lines: &[String]| -> Vec<String> { balance_wrapped_sgr(lines.iter().flat_map(|l| wrap_text_with_ansi(&validate_display_line(l), width)).collect()) };
    let mut line_count = 1;
    let mut prefix_end = sections.result_text.len();
    for (i, b) in sections.result_text.bytes().enumerate() {
        if b != b'\n' {
            continue;
        }
        if line_count == TOOL_RESULT_MAX_EXPANDED_LINES {
            prefix_end = i;
        }
        line_count += 1;
    }
    let omitted = line_count.saturating_sub(TOOL_RESULT_MAX_EXPANDED_LINES);
    let result_lines: Vec<String> = sections.result_text[..prefix_end].split('\n').map(str::to_string).collect();
    let result_lines = wrap(&result_lines);
    let mut shown: Vec<String> = result_lines.iter().take(TOOL_RESULT_MAX_EXPANDED_LINES).cloned().collect();
    if omitted > 0 {
        shown.push(format!("... {omitted} more lines"));
    } else if result_lines.len() > TOOL_RESULT_MAX_EXPANDED_LINES {
        shown.push(format!("... {} more lines", result_lines.len() - TOOL_RESULT_MAX_EXPANDED_LINES));
    }
    let mut out = wrap(&sections.call_lines);
    out.extend(wrap(&sections.status_lines));
    out.extend(shown);
    out
}

/// 원본 `balanceWrappedSgr`: 줄바꿈으로 끊긴 색을 다음 줄 앞에 다시 열고 줄 끝에서 닫는다.
fn balance_wrapped_sgr(lines: Vec<String>) -> Vec<String> {
    const RESETS: [&str; 10] = ["0", "22", "23", "24", "25", "27", "28", "29", "39", "49"];
    let re = regex::Regex::new(r"\x1b\[([0-9;]*)m").expect("정규식");
    let mut active: Option<String> = None;
    lines
        .into_iter()
        .map(|line| {
            let prefix = active.clone().unwrap_or_default();
            let mut last_params: Option<String> = None;
            for cap in re.captures_iter(&line) {
                let params = cap[1].to_string();
                if params.split(';').any(|p| RESETS.contains(&p)) {
                    active = None;
                } else {
                    active = Some(cap[0].to_string());
                }
                last_params = Some(params);
            }
            let close = !prefix.is_empty() || last_params.is_some_and(|p| !p.split(';').any(|x| x == "0"));
            format!("{prefix}{line}{}", if close { "\x1b[0m" } else { "" })
        })
        .collect()
}

/// 원본 `validateDisplayLine`: SGR(0~255 인자)만 남기고 나머지 제어열·제어 문자를 지운다. 탭은 공백 넷.
pub fn validate_display_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let sgr = regex::Regex::new(r"^\x1b\[([0-9]{1,3}(?:;[0-9]{1,3})*)m").expect("정규식");
    while i < chars.len() {
        let c = chars[i];
        if c == '\t' {
            out.push_str("    ");
            i += 1;
            continue;
        }
        if c == '\x1b' {
            let next = chars.get(i + 1).copied();
            if next == Some('[') {
                let rest: String = chars[i..].iter().collect();
                if let Some(m) = sgr.captures(&rest)
                    && m[0].len() <= 64
                    && m[1].split(';').all(|p| p.parse::<u32>().is_ok_and(|n| n <= 255))
                {
                    out.push_str(&m[0]);
                    i += m[0].chars().count();
                    continue;
                }
                // 끝 글자(`@`~`~`)까지 건너뛴다.
                let mut j = i + 2;
                while j < chars.len() && !('@'..='~').contains(&chars[j]) {
                    j += 1;
                }
                i = j.min(chars.len().saturating_sub(1)) + 1;
                continue;
            }
            if matches!(next, Some(']' | 'P' | '_' | '^' | 'X')) {
                let mut j = i + 2;
                let mut end = chars.len().saturating_sub(1);
                while j < chars.len() {
                    if chars[j] == '\x07' {
                        end = j;
                        break;
                    }
                    if chars[j] == '\x1b' && chars.get(j + 1) == Some(&'\\') {
                        end = j + 1;
                        break;
                    }
                    j += 1;
                }
                i = end + 1;
                continue;
            }
            i += if next.is_some() { 2 } else { 1 };
            continue;
        }
        let code = c as u32;
        if (0x80..=0x9f).contains(&code) || code < 0x20 || code == 0x7f {
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_selects_the_entry_under_the_pointer() {
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
        let entry = |id: &str| TranscriptEntry {
            id: id.into(),
            kind: "assistant".into(),
            label: id.into(),
            text: format!("{id} text"),
            metadata: Value::Null,
            copyable: true,
            foldable: false,
            raw_viewable: false,
            tool: None,
        };
        let options = TranscriptViewerOptions { on_close: Box::new(|| {}), copy_to_clipboard: Box::new(|_| {}), request_render: Box::new(|| {}), terminal_rows: Box::new(|| 40) };
        let mut viewer = TranscriptViewerOverlay::new(vec![entry("a"), entry("b"), entry("c")], options);
        let lines = viewer.render(60);
        // 원본 `contentLine = scroll + localY - contentOrigin`(origin = 머리말 + 2)은 1부터 센 `localY`에서 한 줄 아래 내용을 가리킨다:
        // 셋째 항목 글 줄을 고르려면 그 바로 윗줄을 누른다(원본과 같은 셈).
        let row = lines.iter().position(|l| gjc_tui::mouse::strip_terminal_controls(l).contains("c text")).unwrap();
        let click = |kind, y| gjc_tui::mouse::MouseEvent { kind, direction: 0, x: 5, y: 40, local_x: Some(5), local_y: Some(y) };
        viewer.handle_mouse(&click(gjc_tui::mouse::MouseKind::Click, row));
        assert_eq!(viewer.selected_id(), Some("c"));
        viewer.handle_mouse(&click(gjc_tui::mouse::MouseKind::Release, row - 1));
        assert_eq!(viewer.selected_id(), Some("c"), "누름이 아닌 사건은 무시한다");
        viewer.handle_mouse(&click(gjc_tui::mouse::MouseKind::Click, 1));
        assert_eq!(viewer.selected_id(), Some("c"), "테두리 줄은 항목이 아니다");
    }

    #[test]
    fn validate_keeps_sgr_and_drops_controls() {
        assert_eq!(validate_display_line("a\x1b[31mb\x1b[0m\tc"), "a\x1b[31mb\x1b[0m    c");
        assert_eq!(validate_display_line("x\x1b[2Ky"), "xy");
        assert_eq!(validate_display_line("x\x1b]0;title\x07y"), "xy");
        assert_eq!(validate_display_line("x\x1b[300my"), "xy");
        assert_eq!(validate_display_line("a\u{1}b\u{9b}c"), "abc");
    }

    #[test]
    fn balance_reopens_color_on_wrapped_lines() {
        let out = balance_wrapped_sgr(vec!["\x1b[31mab".into(), "cd\x1b[0m".into(), "ef".into()]);
        assert_eq!(out, vec!["\x1b[31mab\x1b[0m", "\x1b[31mcd\x1b[0m\x1b[0m", "ef"]);
    }

    #[test]
    fn tool_args_and_results() {
        let args = serde_json::json!({"command": "ls\t-l", "_i": "x"});
        let t = ToolDescriptor::new("bash", &args, Some("목록"), "", None, false, true);
        assert_eq!(tool_display_text(&t, false), "ls    -l\n목록");
        assert_eq!(tool_display_text(&t, true), "ls    -l\n목록\n✓ done");
        let t = ToolDescriptor::new("other", &serde_json::json!({"a": 1, "_i": "x", "b": "s"}), None, "boom", None, true, true);
        assert_eq!(compose_tool_text(&t), "a: 1, b: s\n✗ boom");
        let t = ToolDescriptor::new("search", &serde_json::json!({"pattern": "p", "paths": ["a", "b"]}), None, "", None, false, false);
        assert_eq!(compose_tool_text(&t), "pattern: p, paths: a, b\n⏳ pending");
        let long = (0..150).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        assert!(expanded_tool_result(&long).ends_with("\n... 50 more lines"));
    }
}

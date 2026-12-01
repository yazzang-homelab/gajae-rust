//! 연속된 `read` 호출을 한 줄 요약으로 묶는 컴포넌트(원본 `modes/components/read-tool-group.ts`의 `ReadToolGroupComponent`).
//!
//! 이식하지 않은 것(이유): `consumeVisibleTranscriptChange`(보이는 변화 감지)는 이 실행기의 렌더 요청이 항상 다시 그리게 하므로 두지 않았다.
//! 원본의 `InternalUrlRouter.instance().canHandle`은 라우터가 처음 등록하는 9개 스킴만으로 판정한다([`read_args_target_internal_url`]).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tools::path::split_path_and_sel;
use gjc_tui::component::{Component, ComponentRef, Container};
use gjc_tui::components::Text;
use serde_json::Value;

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::tool_render::lang_from_path::get_language_from_path;
use crate::tool_render::render_utils::{PREVIEW_OUTPUT_COLLAPSED, shorten_path};
use crate::tool_render::tui_blocks::{CellStatus, CodeCellOptions, render_code_cell};
use crate::tool_render::{ToolResultView, truthy};

/// 원본 `readArgsTarget`: `path`가 문자열이면 그것, 아니면 `file_path`(옛 별칭).
fn read_args_target(args: &Value) -> Option<&str> {
    let o = args.as_object()?;
    o.get("path").and_then(Value::as_str).or_else(|| o.get("file_path").and_then(Value::as_str))
}

/// 원본 `readArgsHaveTarget`.
pub fn read_args_have_target(args: &Value) -> bool {
    read_args_target(args).is_some()
}

/// 원본 `readArgsTargetInternalUrl`: 대상이 내부 URL 라우터가 처리하는 `scheme://`이면 묶음에 넣지 않고 전체 도구 상자로 그린다.
/// `embedded:`는 슬래시 없는 표기(`normalizeInternalUrlInput`)도 같은 스킴으로 본다.
pub fn read_args_target_internal_url(args: &Value) -> bool {
    const SCHEMES: [&str; 9] = ["gjc", "agent", "artifact", "memory", "local", "rule", "issue", "pr", "embedded"];
    let Some(target) = read_args_target(args).filter(|t| !t.is_empty()) else { return false };
    let lower_head = |n: usize| target.get(..n).map(str::to_ascii_lowercase);
    if lower_head(9).as_deref() == Some("embedded:") && !target[9..].starts_with("//") {
        return true;
    }
    let Some(idx) = target.find("://") else { return false };
    let scheme = &target[..idx];
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
    valid && SCHEMES.contains(&scheme.to_ascii_lowercase().as_str())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    Success,
    Warning,
    Error,
}

struct ReadEntry {
    tool_call_id: String,
    path: String,
    status: Status,
    corrected_from: Option<String>,
    content_text: Option<String>,
    conflict_count: Option<u64>,
}

/// 코드 셀 미리보기 한 칸(원본 `#addContentPreview`의 폭별 결과 기억 컴포넌트).
struct PreviewCell {
    code: String,
    language: Option<&'static str>,
    title: String,
    status: Status,
    expanded: bool,
    cached: Option<(usize, Vec<String>)>,
}

impl Component for PreviewCell {
    fn render(&mut self, width: usize) -> Vec<String> {
        if let Some((w, lines)) = &self.cached
            && *w == width
        {
            return lines.clone();
        }
        let mut o = CodeCellOptions::new(&self.code, width);
        o.language = self.language;
        o.title = Some(&self.title);
        o.status = Some(match self.status {
            Status::Success => CellStatus::Complete,
            Status::Warning => CellStatus::Warning,
            Status::Error => CellStatus::Error,
            Status::Pending => CellStatus::Pending,
        });
        o.expanded = self.expanded;
        o.code_max_lines = PREVIEW_OUTPUT_COLLAPSED;
        let lines = render_code_cell(&o, &theme());
        self.cached = Some((width, lines.clone()));
        lines
    }
    fn invalidate(&mut self) {
        self.cached = None;
    }
    fn name(&self) -> &'static str {
        "ReadToolPreview"
    }
}

pub struct ReadToolGroupComponent {
    root: Container,
    entries: Vec<ReadEntry>,
    expanded: bool,
    manually_expanded: Option<bool>,
    show_content_preview: bool,
    home: Option<String>,
}

impl ReadToolGroupComponent {
    pub fn new(show_content_preview: bool, home: Option<String>) -> Self {
        let mut this = Self { root: Container::new(), entries: Vec::new(), expanded: false, manually_expanded: None, show_content_preview, home };
        this.update_display();
        this
    }

    /// 원본 `updateArgs`.
    pub fn update_args(&mut self, args: &Value, tool_call_id: &str) {
        let get = |k: &str| args.get(k).filter(|v| truthy(Some(v))).and_then(Value::as_str).map(str::to_string);
        let base = get("file_path").or_else(|| get("path")).unwrap_or_default();
        let raw_path = match get("sel") {
            Some(sel) => format!("{base}:{sel}"),
            None => base,
        };
        match self.entries.iter_mut().find(|e| e.tool_call_id == tool_call_id) {
            Some(e) => e.path = raw_path,
            None => self.entries.push(ReadEntry { tool_call_id: tool_call_id.to_string(), path: raw_path, status: Status::Pending, corrected_from: None, content_text: None, conflict_count: None }),
        }
        self.update_display();
    }

    /// 원본 `updateResult`: 부분 결과는 무시한다.
    pub fn update_result(&mut self, result: &ToolResultView, is_partial: bool, tool_call_id: &str) {
        let Some(entry) = self.entries.iter_mut().find(|e| e.tool_call_id == tool_call_id) else { return };
        if is_partial {
            return;
        }
        let details = result.details.as_ref();
        let suffix = details.and_then(|d| d.get("suffixResolution")).and_then(|s| Some((s.get("from")?.as_str()?, s.get("to")?.as_str()?)));
        match suffix {
            Some((from, to)) => {
                entry.path = to.to_string();
                entry.corrected_from = Some(from.to_string());
            }
            None => entry.corrected_from = None,
        }
        entry.conflict_count = details.and_then(|d| d.get("conflictCount")).and_then(Value::as_f64).filter(|n| *n > 0.0).map(|n| n as u64);
        entry.status = if result.is_error {
            Status::Error
        } else if suffix.is_some() {
            Status::Warning
        } else {
            Status::Success
        };
        entry.content_text = result.text_parts().first().map(|t| t.to_string());
        self.update_display();
    }

    pub fn set_args_complete(&mut self) {
        self.update_display();
    }

    /// 자동 펼침: 직접 접고 편 선택이 있으면 따른다.
    pub fn set_expanded(&mut self, expanded: bool) {
        if self.manually_expanded.is_some() {
            return;
        }
        self.expanded = expanded;
        self.update_display();
    }

    pub fn set_manually_expanded(&mut self, expanded: bool) {
        self.manually_expanded = Some(expanded);
        self.expanded = expanded;
        self.update_display();
    }

    fn should_render_preview(&self, e: &ReadEntry) -> bool {
        self.show_content_preview && e.content_text.is_some()
    }

    fn format_path(&self, e: &ReadEntry) -> String {
        let t = theme();
        let file_path = shorten_path(&e.path, self.home.as_deref());
        let mut display = if file_path.is_empty() { t.fg(ThemeColor::ToolOutput, "…") } else { t.fg(ThemeColor::Accent, &file_path) };
        if let Some(from) = &e.corrected_from {
            display.push_str(&t.fg(ThemeColor::Dim, &format!(" (corrected from {})", shorten_path(from, self.home.as_deref()))));
        }
        if let Some(n) = e.conflict_count.filter(|n| *n > 0) {
            display.push_str(&format!(" {}", t.fg(ThemeColor::Warning, &format!("(⚠ {n} conflict{})", if n == 1 { "" } else { "s" }))));
        }
        display
    }

    fn format_status(status: Status) -> String {
        let t = theme();
        match status {
            Status::Success => t.fg(ThemeColor::Success, t.symbol("status.success")),
            Status::Warning => t.fg(ThemeColor::Warning, t.symbol("status.warning")),
            Status::Error => t.fg(ThemeColor::Error, t.symbol("status.error")),
            Status::Pending => t.fg(ThemeColor::Dim, t.symbol("status.pending")),
        }
    }

    fn preview_cell(&self, e: &ReadEntry) -> ComponentRef {
        let file_path = shorten_path(&e.path, self.home.as_deref());
        let correction = e.corrected_from.as_ref().map(|f| format!(" (corrected from {})", shorten_path(f, self.home.as_deref()))).unwrap_or_default();
        let title = if file_path.is_empty() { "Read".to_string() } else { format!("Read {file_path}{correction}") };
        Rc::new(RefCell::new(PreviewCell {
            code: e.content_text.clone().unwrap_or_default(),
            language: get_language_from_path(split_path_and_sel(&e.path).0),
            title,
            status: e.status,
            expanded: self.expanded,
            cached: None,
        }))
    }

    /// 원본 `#updateDisplay`: 자식을 지우고 요약 줄과 미리보기를 다시 짓는다.
    fn update_display(&mut self) {
        let t = theme();
        self.root.clear();
        let title = t.fg(ThemeColor::ToolTitle, &t.bold("Read"));
        let bullet = t.symbol("format.bullet").to_string();
        let mut text = Text::new("", 0, 0, None);
        let add_text = |root: &mut Container, text: Text| root.add_child(Rc::new(RefCell::new(text)));
        if self.entries.is_empty() {
            text.set_text(format!(" {bullet} {title}"));
            add_text(&mut self.root, text);
            return;
        }
        if self.entries.len() == 1 {
            let e = &self.entries[0];
            if self.should_render_preview(e) {
                let cell = self.preview_cell(e);
                self.root.add_child(cell);
            } else {
                let line = format!(" {} {title} {}", Self::format_status(e.status), self.format_path(e));
                text.set_text(js_trim_end_str(&line));
                add_text(&mut self.root, text);
            }
            return;
        }
        let header = format!("{title}{}", t.fg(ThemeColor::Dim, &format!(" ({})", self.entries.len())));
        let mut lines = vec![format!(" {bullet} {header}")];
        let plain: Vec<&ReadEntry> = self.entries.iter().filter(|e| !self.should_render_preview(e)).collect();
        let total = plain.len();
        for (i, e) in plain.iter().enumerate() {
            let connector = t.symbol(if i == total - 1 { "tree.last" } else { "tree.branch" });
            let line = format!("   {} {} {}", t.fg(ThemeColor::Dim, connector), Self::format_status(e.status), self.format_path(e));
            lines.push(js_trim_end_str(&line));
        }
        text.set_text(lines.join("\n"));
        add_text(&mut self.root, text);
        let previews: Vec<ComponentRef> = self.entries.iter().filter(|e| self.should_render_preview(e)).map(|e| self.preview_cell(e)).collect();
        for p in previews {
            self.root.add_child(p);
        }
    }
}

/// JS `trimEnd`(공백·줄바꿈 제거)와 같다.
fn js_trim_end_str(s: &str) -> String {
    crate::js::js_trim_end(s).to_string()
}

impl Component for ReadToolGroupComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.root.render(width)
    }
    fn invalidate(&mut self) {
        self.root.invalidate_all();
        self.update_display();
    }
    fn dispose(&mut self) {
        self.root.dispose_all();
    }
    fn name(&self) -> &'static str {
        "ReadToolGroupComponent"
    }
}

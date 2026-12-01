//! 사용자 bash(`!cmd`) 실행 블록(원본 `modes/components/bash-execution.ts`)과 공용 틀(`execution-shared.ts`).
//! 이식하지 않은 것: SIXEL 통과·IRC 사이드바 대체 문구(`getSixelLineMask`; 이 이식에는 SIXEL 통과가 없다).
//! 원본의 `ui`(TUI)는 애니메이션 시계(`scheduler`)·렌더 요청(`request_render`)으로 풀어 받고, 청크 문 시각은 `now_ms`로 받는다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_core::sanitize::sanitize_text;
use gjc_tools::meta::{TruncationMeta, format_truncation_meta_notice};
use gjc_tui::animation_scheduler::AnimationScheduler;
use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::{Loader, LoaderOptions, Spacer, StyleFn, Text};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{truncate_to_width, visible_width};

use super::dynamic_border::DynamicBorder;
use super::visual_truncate::truncate_to_visual_lines;
use crate::theme::SpinnerType;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

const PREVIEW_LINES: usize = 20;
const STREAMING_LINE_CAP: usize = PREVIEW_LINES * 5;
const MAX_DISPLAY_LINE_CHARS: usize = 4000;
const CHUNK_THROTTLE_MS: u64 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionStatus {
    Running,
    Complete,
    Cancelled,
    Error,
}

/// 원본 `resolveExecutionStatus`.
pub fn resolve_execution_status(exit_code: Option<i64>, cancelled: bool) -> ExecutionStatus {
    if cancelled {
        return ExecutionStatus::Cancelled;
    }
    match exit_code {
        Some(c) if c != 0 => ExecutionStatus::Error,
        _ => ExecutionStatus::Complete,
    }
}

/// 원본 `createCollapsedPreview`: 렌더 폭마다 시각 줄로 다시 자른다.
fn collapsed_preview(preview_text: String, preview_lines: usize) -> ComponentRef {
    struct Preview(String, usize);
    impl Component for Preview {
        fn render(&mut self, width: usize) -> Vec<String> {
            truncate_to_visual_lines(&self.0, self.1, width, 1).visual_lines
        }
    }
    component_ref(Preview(preview_text, preview_lines))
}

/// 원본 `buildStatusFooter`(`suppressHiddenCount`는 SIXEL 통과 전용이라 뺐다). 보일 게 없으면 `None`.
pub fn build_status_footer(status: ExecutionStatus, exit_code: Option<i64>, signal: Option<&str>, truncation: Option<&TruncationMeta>, hidden_line_count: usize) -> Option<Text> {
    let t = theme();
    let mut parts: Vec<String> = Vec::new();
    if hidden_line_count > 0 {
        parts.push(t.fg(ThemeColor::Dim, &format!("… {hidden_line_count} more lines (ctrl+o to expand)")));
    }
    let code = exit_code.map_or_else(|| "undefined".to_string(), |c| c.to_string());
    match status {
        ExecutionStatus::Cancelled => parts.push(t.fg(ThemeColor::Warning, "(cancelled)")),
        ExecutionStatus::Error => parts.push(t.fg(ThemeColor::Error, &match signal.filter(|s| !s.is_empty()) {
            Some(sig) => format!("({sig}, exit {code})"),
            None => format!("(exit {code})"),
        })),
        _ => {}
    }
    if let Some(tr) = truncation {
        parts.push(t.fg(ThemeColor::Warning, &format_truncation_meta_notice(tr)));
    }
    if parts.is_empty() {
        return None;
    }
    Some(Text::new(format!("\n{}", parts.join("\n")), 1, 0, None))
}

pub struct BashExecutionComponent {
    root: Container,
    command: String,
    output_lines: Vec<String>,
    status: ExecutionStatus,
    exit_code: Option<i64>,
    signal: Option<String>,
    loader: Rc<RefCell<Loader>>,
    truncation: Option<TruncationMeta>,
    expanded: bool,
    chunk_gate_until: Option<u64>,
    content: Rc<RefCell<Container>>,
    header: ComponentRef,
    result_persisted: bool,
}

impl BashExecutionComponent {
    pub fn new(command: &str, scheduler: Rc<RefCell<AnimationScheduler>>, request_render: Rc<dyn Fn()>, exclude_from_context: bool, env: &dyn Fn(&str) -> Option<String>, now_ms: u64) -> Self {
        let color = if exclude_from_context { ThemeColor::Dim } else { ThemeColor::BashMode };
        let border: StyleFn = Rc::new(move |s| theme().fg(color, s));
        let mut root = Container::new();
        root.add_child(component_ref(Spacer::new(1)));
        root.add_child(component_ref(DynamicBorder::new(Some(border.clone()))));
        let content = Rc::new(RefCell::new(Container::new()));
        let content_ref: ComponentRef = content.clone();
        root.add_child(content_ref);
        let spinner: StyleFn = Rc::new(move |s| theme().fg(color, s));
        let message: StyleFn = Rc::new(|s| theme().fg(ThemeColor::Muted, s));
        // 원본 `getSymbolTheme().spinnerFrames`는 activity 종류다.
        let frames = theme().get_spinner_frames(SpinnerType::Activity);
        let loader = Rc::new(RefCell::new(Loader::new(scheduler, request_render, spinner, message, "Running… (esc to cancel)", Some(frames), LoaderOptions::default(), env, now_ms)));
        root.add_child(component_ref(DynamicBorder::new(Some(border))));

        let t = theme();
        let label = if exclude_from_context { "shell · no context" } else { "shell" };
        let header = component_ref(Text::new(format!("{} {} {}", t.fg(color, &t.bold(label)), t.fg(ThemeColor::Dim, "·"), t.fg(color, &t.bold(&format!("$ {command}")))), 1, 0, None));
        let loader_ref: ComponentRef = loader.clone();
        {
            let mut c = content.borrow_mut();
            c.add_child(header.clone());
            c.add_child(loader_ref);
        }
        Self { root, command: command.to_string(), output_lines: Vec::new(), status: ExecutionStatus::Running, exit_code: None, signal: None, loader, truncation: None, expanded: false, chunk_gate_until: None, content, header, result_persisted: false }
    }

    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.update_display();
    }

    /// 원본 `appendOutput`: 50ms 창마다 청크 하나만 받고 나머지는 버린다(`setComplete`가 최종 출력으로 바꾼다).
    pub fn append_output(&mut self, chunk: &str, now_ms: u64) {
        if self.chunk_gate_until.is_some_and(|until| now_ms < until) {
            return;
        }
        self.chunk_gate_until = Some(now_ms + CHUNK_THROTTLE_MS);
        let incoming: Vec<&str> = chunk.split('\n').collect();
        if let Some(last) = self.output_lines.len().checked_sub(1) {
            let mut merged = vec![format!("{}{}", self.output_lines[last], incoming[0])];
            merged.extend(incoming[1..].iter().map(|s| s.to_string()));
            let clamped: Vec<String> = merged.iter().map(|l| clamp_display_line(l)).collect();
            self.output_lines[last] = clamped[0].clone();
            self.output_lines.extend(clamped.into_iter().skip(1));
        } else {
            self.output_lines.extend(incoming.iter().map(|l| clamp_display_line(l)));
        }
        if self.output_lines.len() > STREAMING_LINE_CAP {
            let drop = self.output_lines.len() - STREAMING_LINE_CAP;
            self.output_lines.drain(..drop);
        }
        self.update_display();
    }

    pub fn set_complete(&mut self, exit_code: Option<i64>, cancelled: bool, output: Option<&str>, signal: Option<&str>, truncation: Option<TruncationMeta>) {
        self.exit_code = exit_code;
        self.signal = signal.map(str::to_string);
        self.status = resolve_execution_status(exit_code, cancelled);
        self.truncation = truncation;
        if let Some(out) = output {
            let clean = sanitize_text(out);
            self.output_lines = if clean.is_empty() { Vec::new() } else { clean.split('\n').map(clamp_display_line).collect() };
        }
        self.loader.borrow_mut().stop();
        self.update_display();
    }

    fn update_display(&mut self) {
        let available = &self.output_lines;
        let selected: &[String] = if self.expanded { available } else { &available[available.len().saturating_sub(PREVIEW_LINES)..] };
        let hidden = available.len() - selected.len();
        let t = theme();
        let mut c = self.content.borrow_mut();
        c.detach_all();
        c.add_child(self.header.clone());
        if !selected.is_empty() {
            let styled = selected.iter().map(|l| t.fg(ThemeColor::Muted, l)).collect::<Vec<_>>().join("\n");
            if self.expanded {
                c.add_child(component_ref(Text::new(format!("\n{styled}"), 1, 0, None)));
            } else {
                c.add_child(collapsed_preview(format!("\n{styled}"), PREVIEW_LINES));
            }
        }
        if self.status == ExecutionStatus::Running {
            let loader: ComponentRef = self.loader.clone();
            c.add_child(loader);
        } else if let Some(footer) = build_status_footer(self.status, self.exit_code, self.signal.as_deref(), self.truncation.as_ref(), hidden) {
            c.add_child(component_ref(footer));
        }
    }

    /// 원본 `getOutput`.
    pub fn get_output(&self) -> String {
        self.output_lines.join("\n")
    }

    pub fn get_command(&self) -> &str {
        &self.command
    }

    pub fn mark_result_persisted(&mut self) {
        self.result_persisted = true;
    }

    pub fn has_persisted_result(&self) -> bool {
        self.result_persisted
    }
}

/// 원본 `#clampDisplayLine`.
fn clamp_display_line(line: &str) -> String {
    let visible = visible_width(line);
    if visible <= MAX_DISPLAY_LINE_CHARS {
        return line.to_string();
    }
    let omitted = visible - MAX_DISPLAY_LINE_CHARS;
    format!("{}… [{omitted} visible columns omitted]", truncate_to_width(line, MAX_DISPLAY_LINE_CHARS, Ellipsis::Omit, false))
}

impl Component for BashExecutionComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.root.render(width)
    }
    fn invalidate(&mut self) {
        self.root.invalidate();
        self.update_display();
    }
    fn dispose(&mut self) {
        self.root.dispose();
    }
    fn name(&self) -> &'static str {
        "BashExecutionComponent"
    }
}

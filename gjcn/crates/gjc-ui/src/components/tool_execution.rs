//! 도구 호출·결과 한 건(원본 `modes/components/tool-execution.ts`의 `ToolExecutionComponent`).
//!
//! 이식하지 않은 것(이유):
//! - 사용자 정의 도구의 `renderCall`/`renderResult` 분기와 `ensureInvalidate`·HMAC 신뢰 페인트(`armTrustedPaint`): 재구현 도구는 전부 `tool_render`의 내장 렌더러를 쓰고, 신뢰 페인트는 줄을 그대로 돌려줄 뿐이다.
//! - 비동기 편집 diff 미리보기(`#runPreviewDiff`): 전략별 미리보기 계산은 이식하지 않았고, 계산된 미리보기를 `set_edit_diff_preview`로 받는다. 확장 시 스트리밍 자리표시(`renderStreamingPlaceholder`)도 이식하지 않았다.
//! - Kitty 비 PNG 이미지 PNG 변환(`Bun.Image`), SIXEL 통과·IRC 사이드바 대체 문구, 보이는 변화 감지(`consumeVisibleTranscriptChange`).
//! - `eval` 도구 컨텍스트(재구현에 eval 도구가 없다).
//!
//! 원본의 `ui`는 렌더 요청 클로저, 애니메이션 시계는 `scheduler`로 풀어 받는다.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gjc_core::message::UserContentBlock;
use gjc_core::sanitize::sanitize_text;
use gjc_tui::animation_scheduler::{AnimationCadence, AnimationScheduler};
use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::{Box as TuiBox, Image, ImageOptions, ImageTheme, Spacer, StyleFn, Text};
use gjc_tui::components::image::{get_image_dimensions, image_fallback};
use gjc_tui::terminal_capabilities::{ImageProtocol, TerminalInfo};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};
use serde_json::{Map, Value, json};

use crate::js::js_trim_end;
use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::theme;
use crate::tool_render::json_tree::*;
use crate::tool_render::render_utils::{ToolUiStatus, format_expand_hint};
use crate::tool_render::tui_blocks::{StatusLineOptions, render_status_line};
use crate::tool_render::edit::{get_edit_request_target_inventory, get_per_file_edit_render_args, get_per_file_edit_render_context, ordered_distinct_paths};
use crate::tool_render::{RenderOptions, ToolResultView, tool_renderer, truthy};

/// 원본 `BASH_DEFAULT_PREVIEW_LINES`(tools/bash.ts:114).
const BASH_DEFAULT_PREVIEW_LINES: u64 = 10;

fn is_edit_like(name: &str) -> bool {
    name == "edit" || name == "apply_patch"
}

/// 원본 `isToolFailureEnvelope`: `failureKind` 키 하나뿐인 객체.
fn is_tool_failure_envelope(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    o.len() == 1 && matches!(o.get("failureKind").and_then(Value::as_str), Some("argument_validation" | "execution"))
}

pub struct ToolExecutionOptions {
    pub show_images: bool,
    /// 이미지 프로토콜을 정하는 터미널 정보(원본 `TERMINAL`).
    pub terminal: TerminalInfo,
    /// `resolveImageOptions()` 결과.
    pub image_options: ImageOptions,
    pub home: Option<String>,
    pub expand_key: Option<String>,
}

impl Default for ToolExecutionOptions {
    fn default() -> Self {
        Self { show_images: true, terminal: gjc_tui::terminal_capabilities::known_terminal(gjc_tui::terminal_capabilities::TerminalId::Base), image_options: ImageOptions::default(), home: None, expand_key: None }
    }
}

pub struct ToolExecutionComponent {
    root: Container,
    content_box: Rc<RefCell<TuiBox>>,
    content_text: Rc<RefCell<Text>>,
    uses_content_box: bool,
    multi_file_boxes: Vec<ComponentRef>,
    image_children: Vec<ComponentRef>,
    tool_name: String,
    tool_label: String,
    args: Value,
    expanded: bool,
    manually_expanded: Option<bool>,
    options: ToolExecutionOptions,
    is_partial: bool,
    cwd: String,
    result: Option<ToolResultView>,
    edit_mode: Option<String>,
    edit_diff_preview: Option<Vec<Value>>,
    args_complete: bool,
    spinner_frame: Rc<Cell<Option<usize>>>,
    spinner_animation: Option<u64>,
    render_context: Option<Value>,
    scheduler: Rc<RefCell<AnimationScheduler>>,
    request_render: Rc<dyn Fn()>,
    disposed: bool,
}

fn bg_fn(color: ThemeBg) -> StyleFn {
    Rc::new(move |t| theme().bg(color, t))
}

impl ToolExecutionComponent {
    /// `edit_mode`는 원본 `tool.mode`(`edit` 도구일 때만 쓴다), `tool_label`은 `tool?.label`.
    // 인자 8개는 원본 `ToolExecutionComponent` 생성자(toolName, args, options, tool, ui, cwd 등)를 그대로 옮긴 시그니처다.
    #[allow(clippy::too_many_arguments)]
    pub fn new(tool_name: &str, args: Value, options: ToolExecutionOptions, tool_label: Option<&str>, edit_mode: Option<&str>, scheduler: Rc<RefCell<AnimationScheduler>>, request_render: Rc<dyn Fn()>, cwd: &str) -> Self {
        let content_box = Rc::new(RefCell::new(TuiBox::new(1, 0, Some(bg_fn(ThemeBg::ToolPendingBg)))));
        let content_text = Rc::new(RefCell::new(Text::new("", 1, 0, Some(bg_fn(ThemeBg::ToolPendingBg)))));
        let uses_content_box = tool_renderer(tool_name).is_some();
        let mut root = Container::new();
        root.add_child(component_ref(Spacer::new(1)));
        if uses_content_box {
            let c: ComponentRef = content_box.clone();
            root.add_child(c);
        } else {
            let c: ComponentRef = content_text.clone();
            root.add_child(c);
        }
        let edit_mode = match tool_name {
            "apply_patch" => Some("apply_patch".to_string()),
            "edit" => edit_mode.map(str::to_string),
            _ => None,
        };
        let mut this = Self {
            root,
            content_box,
            content_text,
            uses_content_box,
            multi_file_boxes: Vec::new(),
            image_children: Vec::new(),
            tool_name: tool_name.to_string(),
            tool_label: tool_label.unwrap_or(tool_name).to_string(),
            args,
            expanded: false,
            manually_expanded: None,
            options,
            is_partial: true,
            cwd: cwd.to_string(),
            result: None,
            edit_mode,
            edit_diff_preview: None,
            args_complete: false,
            spinner_frame: Rc::new(Cell::new(None)),
            spinner_animation: None,
            render_context: None,
            scheduler,
            request_render,
            disposed: false,
        };
        this.update_display();
        this
    }

    pub fn update_args(&mut self, args: Value, now_ms: u64) {
        let changed = self.args != args;
        if !changed && self.edit_mode.is_none() {
            return;
        }
        if changed {
            self.args = args;
        }
        self.update_spinner_animation(now_ms);
        self.update_display();
    }

    /// 원본 `setArgsComplete`.
    pub fn set_args_complete(&mut self, now_ms: u64) {
        self.args_complete = true;
        self.update_spinner_animation(now_ms);
        self.update_display();
    }

    /// 원본 `updateResult`.
    pub fn update_result(&mut self, result: ToolResultView, is_partial: bool, now_ms: u64) {
        self.result = Some(result);
        self.is_partial = is_partial;
        self.update_spinner_animation(now_ms);
        self.update_display();
    }

    /// 계산된 편집 diff 미리보기를 받는다(원본 `#runPreviewDiff`가 `#editDiffPreview`를 채우는 자리).
    pub fn set_edit_diff_preview(&mut self, previews: Option<Vec<Value>>) {
        self.edit_diff_preview = previews;
        self.update_display();
    }

    fn update_spinner_animation(&mut self, now_ms: u64) {
        let streaming_args = !self.args_complete && (is_edit_like(&self.tool_name) || self.tool_name == "write");
        let needs = streaming_args;
        if needs && self.spinner_animation.is_none() {
            let frame = self.spinner_frame.clone();
            let request = self.request_render.clone();
            let cb = Box::new(move |_now: f64| {
                let count = theme().spinner_frames().len();
                if count == 0 {
                    return;
                }
                frame.set(Some(frame.get().map_or(0, |f| f + 1) % count));
                request();
            });
            self.spinner_animation = Some(self.scheduler.borrow_mut().register(cb, AnimationCadence::Ms80, now_ms));
        } else if !needs && let Some(id) = self.spinner_animation.take() {
            self.scheduler.borrow_mut().unregister(id);
        }
    }

    pub fn stop_animation(&mut self) {
        if let Some(id) = self.spinner_animation.take() {
            self.scheduler.borrow_mut().unregister(id);
            self.spinner_frame.set(None);
        }
    }

    /// 자동 펼침은 직접 접기 선택이 없을 때만 적용한다.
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

    pub fn set_show_images(&mut self, show: bool) {
        self.options.show_images = show;
        self.update_display();
    }

    fn render_options(&self) -> RenderOptions {
        RenderOptions {
            expanded: self.expanded,
            is_partial: self.is_partial,
            spinner_frame: self.spinner_frame.get(),
            render_context: self.render_context.clone(),
            home: self.options.home.clone(),
            project_dir: Some(self.cwd.clone()),
            expand_key: self.options.expand_key.clone(),
        }
    }

    fn get_call_args_for_render(&self) -> Value {
        if !is_edit_like(&self.tool_name) {
            return self.args.clone();
        }
        let Some(first) = self.edit_diff_preview.as_ref().and_then(|p| p.first()) else { return self.args.clone() };
        let Some(diff) = first.get("diff").filter(|d| truthy(Some(d))) else { return self.args.clone() };
        let mut o: Map<String, Value> = self.args.as_object().cloned().unwrap_or_default();
        o.insert("previewDiff".into(), diff.clone());
        Value::Object(o)
    }

    fn build_render_context(&self) -> Value {
        let mut ctx = Map::new();
        if self.tool_name == "bash" {
            if self.result.is_some() {
                ctx.insert("output".into(), json!(js_trim_end(&self.get_text_output())));
            }
            ctx.insert("expanded".into(), json!(self.expanded));
            ctx.insert("previewLines".into(), json!(BASH_DEFAULT_PREVIEW_LINES));
            // normalizeTimeoutSeconds(args.timeout, 3600): 유한한 숫자만, 1..=3600으로 조인다.
            if let Some(t) = self.args.get("timeout").and_then(Value::as_f64).filter(|t| t.is_finite()) {
                ctx.insert("timeout".into(), json!(t.clamp(1.0, 3600.0)));
            }
        } else if is_edit_like(&self.tool_name) {
            if let Some(m) = &self.edit_mode {
                ctx.insert("editMode".into(), json!(m));
            }
            if let Some(previews) = self.edit_diff_preview.as_ref().filter(|p| !p.is_empty()) {
                let first = &previews[0];
                let (diff, error) = (first.get("diff").filter(|d| truthy(Some(d))), first.get("error").filter(|e| truthy(Some(e))));
                if diff.is_some() || error.is_some() {
                    ctx.insert("editDiffPreview".into(), match error {
                        Some(e) => json!({"error": e}),
                        None => json!({"diff": first.get("diff").cloned().unwrap_or(json!("")), "firstChangedLine": first.get("firstChangedLine").cloned().unwrap_or(Value::Null)}),
                    });
                }
                if previews.iter().any(|p| p.get("path").and_then(Value::as_str).is_some_and(|s| !s.is_empty())) {
                    ctx.insert("perFileDiffPreview".into(), Value::Array(previews.clone()));
                }
            }
            ctx.insert("renderDiff".into(), json!(true));
        }
        Value::Object(ctx)
    }

    fn image_blocks(&self) -> Vec<(&str, &str)> {
        self.result.iter().flat_map(|r| r.content.iter()).filter_map(|b| if let UserContentBlock::Image(i) = b { Some((i.data.as_str(), i.mime_type.as_str())) } else { None }).collect()
    }

    /// 원본 `#getTextOutput`.
    fn get_text_output(&self) -> String {
        let Some(result) = &self.result else { return String::new() };
        let parts: Vec<String> = result.content.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(sanitize_text(&t.text)) } else { None }).collect();
        let mut output = parts.join("\n");
        let images = self.image_blocks();
        if !images.is_empty() && (self.options.terminal.image_protocol.is_none() || !self.options.show_images) {
            let indicators = images.iter().map(|(data, mime)| image_fallback(mime, if data.is_empty() { None } else { get_image_dimensions(data, mime) }, None)).collect::<Vec<_>>().join("\n");
            output = if output.is_empty() { indicators } else { format!("{output}\n{indicators}") };
        }
        output
    }

    /// 원본 `#formatToolExecution`: 렌더러가 없는 도구의 기본 표시.
    fn format_tool_execution(&self) -> String {
        let t = theme();
        let mut lines: Vec<String> = Vec::new();
        let icon = if self.is_partial { ToolUiStatus::Pending } else if self.result.as_ref().is_some_and(|r| r.is_error) { ToolUiStatus::Error } else { ToolUiStatus::Success };
        lines.push(render_status_line(&StatusLineOptions { icon: Some(icon), title: self.tool_label.clone(), ..Default::default() }, &t));
        if !self.expanded
            && let Some(o) = self.args.as_object().filter(|o| !o.is_empty())
        {
            let preview = format_args_inline(o, 70);
            if !preview.is_empty() {
                lines.push(format!(" {} {}", t.fg(ThemeColor::Dim, t.tree().last), t.fg(ThemeColor::Dim, &preview)));
            }
        }
        if self.expanded && !self.args.is_null() {
            lines.push(String::new());
            lines.push(t.fg(ThemeColor::Dim, "Args"));
            let tree = render_json_tree_lines(&self.args, &t, JSON_TREE_MAX_DEPTH_EXPANDED, JSON_TREE_MAX_LINES_EXPANDED, JSON_TREE_SCALAR_LEN_EXPANDED);
            lines.extend(tree.lines);
            if tree.truncated {
                lines.push(t.fg(ThemeColor::Dim, "…"));
            }
            lines.push(String::new());
        }
        if self.result.is_none() {
            return lines.join("\n");
        }
        let text = self.get_text_output();
        let text = js_trim_end(&text);
        if text.is_empty() {
            lines.push(t.fg(ThemeColor::Dim, "(no output)"));
            return lines.join("\n");
        }
        if (text.starts_with('{') || text.starts_with('['))
            && let Ok(parsed) = serde_json::from_str::<Value>(text)
        {
            let (d, l, s) = if self.expanded { (JSON_TREE_MAX_DEPTH_EXPANDED, JSON_TREE_MAX_LINES_EXPANDED, JSON_TREE_SCALAR_LEN_EXPANDED) } else { (JSON_TREE_MAX_DEPTH_COLLAPSED, JSON_TREE_MAX_LINES_COLLAPSED, JSON_TREE_SCALAR_LEN_COLLAPSED) };
            let tree = render_json_tree_lines(&parsed, &t, d, l, s);
            if !tree.lines.is_empty() {
                lines.extend(tree.lines.iter().cloned());
                if !self.expanded {
                    lines.push(format_expand_hint(&t, self.expanded, Some(true)));
                } else if tree.truncated {
                    lines.push(t.fg(ThemeColor::Dim, "…"));
                }
                return lines.join("\n");
            }
        }
        let output_lines: Vec<&str> = text.split('\n').collect();
        let max = if self.expanded { 12 } else { 4 };
        for line in output_lines.iter().take(max) {
            lines.push(t.fg(ThemeColor::ToolOutput, &truncate_to_width(&replace_tabs(line), 80, Ellipsis::Unicode, false)));
        }
        if output_lines.len() > max {
            lines.push(format!("{} {}", t.fg(ThemeColor::Dim, &format!("… {} more lines", output_lines.len() - max)), format_expand_hint(&t, self.expanded, Some(true))));
        } else if !self.expanded {
            lines.push(format_expand_hint(&t, self.expanded, Some(true)));
        }
        lines.join("\n")
    }

    fn remove_multi_file_boxes(&mut self) {
        for b in self.multi_file_boxes.drain(..) {
            self.root.remove_child(&b);
        }
    }

    fn update_display(&mut self) {
        let t = theme();
        let bg: StyleFn = if self.is_partial { bg_fn(ThemeBg::ToolPendingBg) } else if self.result.as_ref().is_some_and(|r| r.is_error) { bg_fn(ThemeBg::ToolErrorBg) } else { bg_fn(ThemeBg::ToolSuccessBg) };
        let renderer = tool_renderer(&self.tool_name);
        let failure_envelope = self.result.as_ref().is_some_and(|r| r.is_error && r.details.as_ref().is_some_and(is_tool_failure_envelope));

        if self.uses_content_box && failure_envelope {
            self.remove_multi_file_boxes();
            let mut b = self.content_box.borrow_mut();
            b.set_bg_fn(Some(bg));
            b.clear();
            b.add_child(component_ref(Text::new(render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Error), title: self.tool_label.clone(), ..Default::default() }, &t), 0, 0, None)));
            let out = self.get_text_output();
            let reason = js_trim_end(&out);
            if !reason.is_empty() {
                b.add_child(component_ref(Text::new(t.fg(ThemeColor::ToolOutput, &replace_tabs(reason)), 0, 0, None)));
            }
        } else if let Some(renderer) = renderer {
            self.remove_multi_file_boxes();
            let per_file = self.result.as_ref().and_then(|r| r.details.as_ref()).and_then(|d| d.get("perFileResults")).and_then(Value::as_array).cloned();
            let requested_edit_files = if is_edit_like(&self.tool_name) { get_edit_request_target_inventory(Some(&self.args), self.edit_mode.as_deref(), self.is_partial).paths.len() } else { 0 };
            if let Some(per_file) = per_file.filter(|p| p.len() > 1 || (self.is_partial && requested_edit_files > 1)) {
                // 여러 파일: 파일마다 따로 도구 호출처럼 상자 하나씩.
                {
                    let mut b = self.content_box.borrow_mut();
                    b.set_bg_fn(None);
                    b.clear();
                }
                let ctx = self.build_render_context();
                self.render_context = Some(ctx.clone());
                let call_args = self.get_call_args_for_render();
                for (i, fr) in per_file.iter().enumerate() {
                    if i > 0 {
                        let sp = component_ref(Spacer::new(1));
                        self.multi_file_boxes.push(sp.clone());
                        self.root.add_child(sp);
                    }
                    let is_err = truthy(fr.get("isError"));
                    let mut file_box = TuiBox::new(1, 0, Some(bg_fn(if is_err { ThemeBg::ToolErrorBg } else { ThemeBg::ToolSuccessBg })));
                    let path = fr.get("path").and_then(Value::as_str).unwrap_or("");
                    let file_opts = RenderOptions { render_context: get_per_file_edit_render_context(Some(&ctx), path), ..self.render_options() };
                    let file_args = get_per_file_edit_render_args(Some(&call_args), path, self.edit_mode.as_deref());
                    let view = ToolResultView { content: Vec::new(), details: Some(fr.clone()), is_error: is_err };
                    file_box.add_child(ref_of(renderer.render_result(&view, &file_opts, &t, file_args.as_ref())));
                    let r = component_ref(file_box);
                    self.multi_file_boxes.push(r.clone());
                    self.root.add_child(r);
                }
                let requested = get_edit_request_target_inventory(Some(&self.args), self.edit_mode.as_deref(), self.is_partial).paths.len();
                let represented = ordered_distinct_paths(per_file.iter().map(|f| f.get("path").and_then(Value::as_str))).len();
                let remaining = requested.saturating_sub(represented);
                if remaining > 0 && self.is_partial {
                    let sp = component_ref(Spacer::new(1));
                    self.multi_file_boxes.push(sp.clone());
                    self.root.add_child(sp);
                    let mut pending = TuiBox::new(1, 0, Some(bg_fn(ThemeBg::ToolPendingBg)));
                    let text = render_status_line(&StatusLineOptions { icon: Some(ToolUiStatus::Pending), title: "Edit".into(), description: Some(t.fg(ThemeColor::Dim, &format!("{remaining} more file{} pending…", if remaining > 1 { "s" } else { "" }))), ..Default::default() }, &t);
                    pending.add_child(component_ref(Text::new(text, 0, 0, None)));
                    let r = component_ref(pending);
                    self.multi_file_boxes.push(r.clone());
                    self.root.add_child(r);
                }
            } else {
                {
                    let mut b = self.content_box.borrow_mut();
                    b.set_bg_fn(if renderer.inline() { None } else { Some(bg) });
                    b.clear();
                }
                let ctx = self.build_render_context();
                self.render_context = Some(ctx);
                let opts = self.render_options();
                let call_args = self.get_call_args_for_render();
                let mut b = self.content_box.borrow_mut();
                if self.result.is_none() || !renderer.merge_call_and_result() {
                    b.add_child(ref_of(renderer.render_call(&call_args, &opts, &t)));
                }
                if let Some(r) = &self.result {
                    b.add_child(ref_of(renderer.render_result(r, &opts, &t, Some(&call_args))));
                }
            }
        } else {
            let mut c = self.content_text.borrow_mut();
            c.set_custom_bg_fn(Some(bg));
            drop(c);
            let text = self.format_tool_execution();
            self.content_text.borrow_mut().set_text(text);
        }

        // 이미지(내장·사용자 정의 공통)
        for c in self.image_children.drain(..) {
            self.root.remove_child(&c);
        }
        if self.result.is_some() {
            let blocks: Vec<(String, String)> = self.image_blocks().into_iter().map(|(d, m)| (d.to_string(), m.to_string())).collect();
            for (data, mime) in blocks {
                if data.is_empty() || mime.is_empty() || self.options.terminal.image_protocol.is_none() || !self.options.show_images {
                    continue;
                }
                // Kitty의 비 PNG는 변환(미이식)이 끝나야 그려지므로 건너뛴다.
                if self.options.terminal.image_protocol == Some(ImageProtocol::Kitty) && mime != "image/png" {
                    continue;
                }
                let spacer = component_ref(Spacer::new(1));
                self.root.add_child(spacer.clone());
                self.image_children.push(spacer);
                let refetch = data.clone();
                let opts = ImageOptions { refetch: Some(Rc::new(move || refetch.clone())), ..self.options.image_options.clone() };
                let mut img = Image::new(&data, &mime, ImageTheme { fallback_color: Rc::new(|s| theme().fg(ThemeColor::ToolOutput, s)) }, opts, None);
                img.set_terminal_info(self.options.terminal);
                let r = component_ref(img);
                self.root.add_child(r.clone());
                self.image_children.push(r);
            }
        }
    }
}

fn ref_of(c: Box<dyn Component>) -> ComponentRef {
    Rc::new(RefCell::new(BoxedComponent(c)))
}

struct BoxedComponent(Box<dyn Component>);

impl Component for BoxedComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.0.render(width)
    }
    fn invalidate(&mut self) {
        self.0.invalidate();
    }
    fn dispose(&mut self) {
        self.0.dispose();
    }
}

impl Component for ToolExecutionComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.root.render(width)
    }
    fn invalidate(&mut self) {
        self.root.invalidate();
        self.update_display();
    }
    fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.stop_animation();
        self.root.dispose();
    }
    fn name(&self) -> &'static str {
        "ToolExecutionComponent"
    }
}

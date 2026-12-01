//! 어시스턴트 메시지 한 건(원본 `components/assistant-message.ts`): 생각 블록·마크다운 본문·스트리밍·오류/중단 표시.
//!
//! 이식하지 않은 것(이유):
//! - deep-interview 렌더 미들웨어(`renderDeepInterviewAssistantText`): 별도 워크플로 모듈이라 이 컴포넌트의 범위 밖이다. "Round N | …" 꼴 본문은 일반 마크다운으로 그려진다.
//! - SVG 도형(`resolveSvgFigure`): 터미널 그래픽 프로토콜이 있을 때만 쓰이는 `SvgFigure`가 gjc-tui에 없다.
//! - Kitty의 비 PNG 도구 이미지 PNG 변환(`Bun.Image`): 변환이 끝나기 전의 원본 동작(대체 문구)만 낸다.
//! - 뷰포트 앵커 원천(`viewportAnchorId`)과 마크다운 `setOnStaleThrottle` 재그리기 요청: gjc-tui에 없다.
//! - 안전 중단 힌트의 대체 모델 선택(`hintSession`): 모델 해석기가 없어 세션이 없을 때의 고정 안내만 낸다.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

use gjc_core::message::{AssistantContent, AssistantMessage, ImageContent, StopReason, Usage};
use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::{DefaultTextStyle, Image, ImageOptions, ImageTheme, Markdown, Spacer, Text};
use gjc_tui::terminal_capabilities::{ImageProtocol, TerminalInfo};
use regex::Regex;

use crate::js::{format_number, js_trim};
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;

const THINKING_REPETITION_ELIDE_MIN_RUN: usize = 24;
const THINKING_REPETITION_VISIBLE_TOKENS: usize = 3;

/// 원본 `SILENT_ABORT_MARKER`(session/messages.ts:102).
pub const SILENT_ABORT_MARKER: &str = "__gjc.silent_abort__";

pub fn is_silent_abort(error_message: Option<&str>) -> bool {
    error_message == Some(SILENT_ABORT_MARKER)
}

fn legacy_safety_stop_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:refusal(?: \([^()\s\r\n](?:[^()\r\n]*[^()\s\r\n])?\))?(?:: \S(?:[^\r\n]*\S)?)?|content flagged by safety filters|blocked under anthropic's usage policy\.|provider finish_reason: content_filter)[ \t]*\z").unwrap()
    })
}

/// 원본 `isProviderSafetyStop`: 형식 있는 `errorKind` 또는 예전 문구.
pub fn is_provider_safety_stop(message: &AssistantMessage) -> bool {
    message.stop_reason == StopReason::Error
        && (message.extra.get("errorKind").and_then(|v| v.as_str()) == Some("provider_safety_stop")
            || message.error_message.as_deref().is_some_and(|m| legacy_safety_stop_re().is_match(m)))
}

/// 원본 `resolveProviderSafetyStopHint`(세션 없음): 안전 중단이 아니면 `None`.
pub fn resolve_provider_safety_stop_hint(message: &AssistantMessage) -> Option<String> {
    if !is_provider_safety_stop(message) {
        return None;
    }
    let head = "Provider safety stop: the provider refused this request and the turn ended without retry. Such refusals are often specific to the (model, context) pair — this conversation is not necessarily at fault and does not need to be discarded.";
    let tail = "The session can continue after a manual model switch: run /model <provider/model> or open the model selector with /model.";
    Some(format!("{head} {tail}"))
}

/// 같은 낱말이 24번 넘게 연달아 나오는 생각 폭주를 접는다(원본 `elideRunawayThinkingRepetition`).
pub fn elide_runaway_thinking_repetition(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[\p{L}\p{N}_'-]{1,32}").unwrap());
    let tokens: Vec<(&str, String, usize, usize)> = re.find_iter(text).map(|m| (m.as_str(), m.as_str().to_lowercase(), m.start(), m.end())).collect();
    let mut run_start = 0;
    for i in 1..=tokens.len() {
        if i < tokens.len() && tokens[i].1 == tokens[i - 1].1 {
            continue;
        }
        let run_length = i - run_start;
        if run_length >= THINKING_REPETITION_ELIDE_MIN_RUN {
            let first = &tokens[run_start];
            let last = &tokens[i - 1];
            let visible_count = THINKING_REPETITION_VISIBLE_TOKENS.min(run_length);
            let visible = vec![first.0; visible_count].join(" ");
            let omitted = run_length - visible_count;
            let marker = format!("{visible} … [thinking loop elided: \"{}\" repeated {omitted} more times]", first.0);
            return js_trim(&format!("{}{marker}{}", &text[..first.2], &text[last.3..])).to_string();
        }
        run_start = i;
    }
    text.to_string()
}

/// 원본이 전역 `settings`·`TERMINAL`에서 읽는 값을 인자로 받는다.
#[derive(Clone)]
pub struct AssistantMessageOptions {
    pub hide_thinking_block: bool,
    /// `display.showTokenUsage`
    pub show_token_usage: bool,
    /// 그림 프로토콜 판정에 쓰는 터미널(원본 전역 `TERMINAL`).
    pub terminal: TerminalInfo,
    /// `resolveImageOptions()` 결과.
    pub image_options: ImageOptions,
}

impl Default for AssistantMessageOptions {
    fn default() -> Self {
        Self { hide_thinking_block: false, show_token_usage: false, terminal: gjc_tui::terminal_capabilities::known_terminal(gjc_tui::terminal_capabilities::TerminalId::Base), image_options: ImageOptions::default() }
    }
}

/// 블록(인덱스)별로 살려 두는 마크다운. 원본 `#contentBlocksCache`(WeakMap, 블록 객체 키).
struct CachedBlock {
    thinking: bool,
    source: String,
    component: Rc<RefCell<Markdown>>,
}

pub struct AssistantMessageComponent {
    container: Container,
    content_container: Rc<RefCell<Container>>,
    /// 원본은 필드 초기화 때 한 번 만든다(테마가 바뀌어도 다시 만들지 않는다).
    response_header: ComponentRef,
    last_message: Option<AssistantMessage>,
    tool_images_by_call_id: Vec<(String, Vec<ImageContent>)>,
    usage_info: Option<Usage>,
    options: AssistantMessageOptions,
    blocks_cache: Vec<Option<CachedBlock>>,
    last_streaming: bool,
    markdown_clock: Option<Rc<dyn Fn() -> f64>>,
    on_visible_mutation: Option<Box<dyn FnMut()>>,
    visible_signature: String,
    visible_signature_initialized: bool,
    tool_images_revision: u64,
    disposed: bool,
}

impl AssistantMessageComponent {
    pub fn new(message: Option<&AssistantMessage>, options: AssistantMessageOptions) -> Self {
        let content_container = Rc::new(RefCell::new(Container::new()));
        let mut container = Container::new();
        container.add_child(content_container.clone() as ComponentRef);
        let mut c = Self {
            container,
            content_container,
            response_header: component_ref(Text::new({ let t = theme(); t.bold(&t.fg(ThemeColor::StatusLineModel, "gajae")) }, 1, 0, None)),
            last_message: None,
            tool_images_by_call_id: Vec::new(),
            usage_info: None,
            options,
            blocks_cache: Vec::new(),
            last_streaming: false,
            markdown_clock: None,
            on_visible_mutation: None,
            visible_signature: String::new(),
            visible_signature_initialized: false,
            tool_images_revision: 0,
            disposed: false,
        };
        if let Some(m) = message {
            c.update_content(m, false);
        }
        c.visible_signature = c.visible_content_signature();
        c.visible_signature_initialized = true;
        c
    }

    /// 보이는 내용이 바뀔 때 불린다(원본 `onVisibleMutation`).
    pub fn set_on_visible_mutation(&mut self, f: Option<Box<dyn FnMut()>>) {
        self.on_visible_mutation = f;
    }

    /// 마크다운 스트리밍 스로틀 시계 주입(시험용, 원본 `__setMarkdownNowForTest`). 밀리초.
    pub fn set_markdown_clock(&mut self, now: Rc<dyn Fn() -> f64>) {
        self.markdown_clock = Some(now);
    }

    pub fn set_show_token_usage(&mut self, show: bool) {
        self.options.show_token_usage = show;
    }

    fn visible_content_signature(&self) -> String {
        let mut content: Vec<String> = Vec::new();
        let message = self.last_message.as_ref();
        let mut has_markdown = false;
        for block in message.map(|m| m.content.as_slice()).unwrap_or(&[]) {
            match block {
                AssistantContent::Text(t) if !js_trim(&t.text).is_empty() => {
                    content.push(format!("text:{}", js_trim(&t.text)));
                    has_markdown = true;
                }
                AssistantContent::Thinking(t) if !js_trim(&t.thinking).is_empty() => {
                    content.push(if self.options.hide_thinking_block { "thinking".to_string() } else { format!("thinking:{}", elide_runaway_thinking_repetition(js_trim(&t.thinking))) });
                    if !self.options.hide_thinking_block {
                        has_markdown = true;
                    }
                }
                _ => {}
            }
        }
        if has_markdown {
            content.insert(0, if self.last_streaming { "streaming" } else { "final" }.to_string());
        }
        let has_tool_calls = message.is_some_and(|m| m.content.iter().any(|b| matches!(b, AssistantContent::ToolCall(_))));
        let err = message.and_then(|m| m.error_message.as_deref());
        let stop = message.map(|m| m.stop_reason);
        if !has_tool_calls && stop == Some(StopReason::Aborted) && !is_silent_abort(err) {
            content.push(format!("aborted:{}", err.unwrap_or("")));
        } else if !has_tool_calls && stop == Some(StopReason::Error) {
            content.push(format!("error:{}", err.unwrap_or("")));
        } else if err.is_some_and(|e| !e.is_empty()) && !is_silent_abort(err) && stop != Some(StopReason::Aborted) && stop != Some(StopReason::Error) {
            content.push(format!("message-error:{}", err.unwrap_or("")));
        }
        if let Some(m) = message
            && !has_tool_calls
            && is_provider_safety_stop(m)
        {
            content.push(format!("safety-hint:{}", resolve_provider_safety_stop_hint(m).unwrap_or_default()));
        }
        if self.options.show_token_usage
            && let Some(u) = &self.usage_info
        {
            content.push(format!("usage:{}:{}:{}:{}", u.input, u.cache_write, u.output, u.cache_read));
        }
        content.push(format!("images:{}:0", self.tool_images_revision));
        content.join("\u{0}")
    }

    fn notify_visible_mutation(&mut self) {
        if self.disposed {
            return;
        }
        let after = self.visible_content_signature();
        if after == self.visible_signature {
            return;
        }
        self.visible_signature = after;
        if self.visible_signature_initialized
            && let Some(f) = self.on_visible_mutation.as_mut()
        {
            f();
        }
    }

    pub fn set_hide_thinking_block(&mut self, hide: bool) {
        if self.disposed || self.options.hide_thinking_block == hide {
            return;
        }
        self.options.hide_thinking_block = hide;
        self.notify_visible_mutation();
    }

    /// 원본 `setToolResultImages`.
    pub fn set_tool_result_images(&mut self, tool_call_id: &str, images: &[ImageContent]) {
        if self.disposed || tool_call_id.is_empty() {
            return;
        }
        let valid: Vec<ImageContent> = images.iter().filter(|i| !i.data.is_empty() && !i.mime_type.is_empty()).cloned().collect();
        let previous = self.tool_images_by_call_id.iter().find(|(id, _)| id == tool_call_id).map(|(_, v)| v.as_slice()).unwrap_or(&[]);
        if previous == valid.as_slice() {
            return;
        }
        self.tool_images_revision += 1;
        if valid.is_empty() {
            self.tool_images_by_call_id.retain(|(id, _)| id != tool_call_id);
        } else if let Some(e) = self.tool_images_by_call_id.iter_mut().find(|(id, _)| id == tool_call_id) {
            e.1 = valid;
        } else {
            self.tool_images_by_call_id.push((tool_call_id.to_string(), valid));
        }
        if let Some(m) = self.last_message.clone() {
            self.update_content(&m, self.last_streaming);
        }
    }

    pub fn set_usage_info(&mut self, usage: Usage) {
        if self.disposed {
            return;
        }
        self.usage_info = Some(usage);
        if let Some(m) = self.last_message.clone() {
            self.update_content(&m, self.last_streaming);
        }
    }

    fn new_markdown(&self, text: &str, thinking: bool) -> Markdown {
        let mut md = if thinking {
            let style = DefaultTextStyle { color: Some(Rc::new(|v| theme().fg(ThemeColor::ThinkingText, v))), italic: true, ..Default::default() };
            Markdown::new(text, 1, 0, get_markdown_theme(), Some(style), 2)
        } else {
            Markdown::new(text, 1, 0, get_markdown_theme(), None, 2)
        };
        md.set_terminal_info(self.options.terminal);
        if let Some(c) = &self.markdown_clock {
            md.set_clock(c.clone());
        }
        md
    }

    /// 본문/생각 블록의 마크다운(원본 `#renderTextBlock`·`#renderThinkingBlock`).
    fn render_markdown_block(&mut self, index: usize, source: &str, thinking: bool, streaming: bool) -> ComponentRef {
        if self.blocks_cache.len() <= index {
            self.blocks_cache.resize_with(index + 1, || None);
        }
        if let Some(c) = &self.blocks_cache[index]
            && c.thinking == thinking
        {
            if c.source == source {
                c.component.borrow_mut().set_streaming(streaming);
                return c.component.clone() as ComponentRef;
            }
            let trimmed = if thinking { elide_runaway_thinking_repetition(js_trim(source)) } else { js_trim(source).to_string() };
            c.component.borrow_mut().set_text_streaming(&trimmed, streaming);
            let comp = c.component.clone();
            self.blocks_cache[index].as_mut().unwrap().source = source.to_string();
            return comp as ComponentRef;
        }
        let trimmed = if thinking { elide_runaway_thinking_repetition(js_trim(source)) } else { js_trim(source).to_string() };
        let md = Rc::new(RefCell::new(self.new_markdown(&trimmed, thinking)));
        md.borrow_mut().set_streaming(streaming);
        self.blocks_cache[index] = Some(CachedBlock { thinking, source: source.to_string(), component: md.clone() });
        md as ComponentRef
    }

    /// 도구 결과 이미지 자식들(원본 `#toolImageDescriptors`).
    fn tool_image_children(&self) -> Vec<ComponentRef> {
        let entries: Vec<&ImageContent> = self.tool_images_by_call_id.iter().flat_map(|(_, v)| v.iter()).collect();
        if entries.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<ComponentRef> = vec![component_ref(Spacer::new(1))];
        for image in entries {
            // Kitty의 비 PNG는 변환이 끝나야 그려지므로(미이식) 대체 문구로 남는다.
            let displayable = self.options.terminal.image_protocol.is_some() && !(self.options.terminal.image_protocol == Some(ImageProtocol::Kitty) && image.mime_type != "image/png");
            if displayable {
                let data = image.data.clone();
                let opts = ImageOptions { refetch: Some(Rc::new(move || data.clone())), ..self.options.image_options.clone() };
                let mut img = Image::new(&image.data, &image.mime_type, ImageTheme { fallback_color: Rc::new(|t| theme().fg(ThemeColor::ToolOutput, t)) }, opts, None);
                img.set_terminal_info(self.options.terminal);
                out.push(component_ref(img));
            } else {
                out.push(component_ref(Text::new(theme().fg(ThemeColor::ToolOutput, &format!("[Image: {}]", image.mime_type)), 1, 0, None)));
            }
        }
        out
    }

    /// 원본 `updateContent`. `streaming`은 `options.streaming`.
    pub fn update_content(&mut self, message: &AssistantMessage, streaming: bool) {
        if self.disposed {
            return;
        }
        self.last_message = Some(message.clone());
        self.last_streaming = streaming;

        let n = message.content.len();
        let mut visible_after = vec![false; n];
        let mut has_visible_after = false;
        let mut has_visible = false;
        let mut active_index: Option<usize> = None;
        for i in (0..n).rev() {
            visible_after[i] = has_visible_after;
            let is_visible = match &message.content[i] {
                AssistantContent::Text(t) => !js_trim(&t.text).is_empty(),
                AssistantContent::Thinking(t) => !js_trim(&t.thinking).is_empty(),
                _ => false,
            };
            if is_visible {
                has_visible = true;
                has_visible_after = true;
                if streaming && active_index.is_none() {
                    active_index = Some(i);
                }
            }
        }

        let t = theme();
        let mut children: Vec<ComponentRef> = Vec::new();
        if has_visible {
            children.push(component_ref(Spacer::new(1)));
            children.push(self.response_header.clone());
        }
        for (i, content) in message.content.iter().enumerate() {
            match content {
                AssistantContent::Text(b) if !js_trim(&b.text).is_empty() => {
                    children.push(self.render_markdown_block(i, &b.text, false, streaming && Some(i) == active_index));
                }
                AssistantContent::Thinking(b) if !js_trim(&b.thinking).is_empty() => {
                    if self.options.hide_thinking_block {
                        children.push(component_ref(Text::new(t.italic(&t.fg(ThemeColor::ThinkingText, "Thinking...")), 1, 0, None)));
                    } else {
                        children.push(self.render_markdown_block(i, &b.thinking, true, streaming && Some(i) == active_index));
                    }
                    if visible_after[i] {
                        children.push(component_ref(Spacer::new(1)));
                    }
                }
                _ => {}
            }
        }
        children.extend(self.tool_image_children());

        // 원본 `isTerminal = !streaming || Boolean(message.stopReason)`: stopReason이 항상 있으니 늘 참이다.
        let text_line = |color: ThemeColor, text: &str| component_ref(Text::new(t.fg(color, text), 1, 0, None));
        let has_tool_calls = message.content.iter().any(|c| matches!(c, AssistantContent::ToolCall(_)));
        let err = message.error_message.as_deref();
        if !has_tool_calls {
            if message.stop_reason == StopReason::Aborted && !is_silent_abort(err) {
                let abort_message = match err {
                    Some(m) if !m.is_empty() && m != "Request was aborted" => m,
                    _ => "Operation aborted",
                };
                children.push(component_ref(Spacer::new(1)));
                children.push(text_line(ThemeColor::Error, abort_message));
            } else if message.stop_reason == StopReason::Error {
                let msg = err.filter(|m| !m.is_empty()).unwrap_or("Unknown error");
                children.push(component_ref(Spacer::new(1)));
                children.push(text_line(ThemeColor::Error, &format!("Error: {msg}")));
                if let Some(hint) = resolve_provider_safety_stop_hint(message) {
                    children.push(text_line(ThemeColor::Dim, &hint));
                }
            }
        }
        if let Some(e) = err.filter(|e| !e.is_empty())
            && !is_silent_abort(Some(e))
            && message.stop_reason != StopReason::Aborted
            && message.stop_reason != StopReason::Error
        {
            children.push(component_ref(Spacer::new(1)));
            children.push(text_line(ThemeColor::Error, &format!("Error: {e}")));
        }
        if self.options.show_token_usage
            && let Some(u) = &self.usage_info
        {
            let total_input = u.input + u.cache_write;
            let icons = t.icon();
            let mut parts = vec![format!("{} {}", icons.input, format_number(total_input as f64)), format!("{} {}", icons.output, format_number(u.output as f64))];
            if u.cache_read > 0 {
                parts.push(format!("cache: {}", format_number(u.cache_read as f64)));
            }
            children.push(component_ref(Spacer::new(1)));
            children.push(text_line(ThemeColor::Dim, &parts.join("  ")));
        }

        self.content_container.borrow_mut().replace_children(children);
        self.notify_visible_mutation();
    }
}

impl Component for AssistantMessageComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }
    fn rendered_rows(&mut self, width: usize) -> usize {
        self.container.rendered_rows(width)
    }
    fn invalidate(&mut self) {
        if self.disposed {
            return;
        }
        self.container.invalidate_all();
        if let Some(m) = self.last_message.clone() {
            self.update_content(&m, self.last_streaming);
        }
    }
    fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.container.dispose_all();
    }
    fn name(&self) -> &'static str {
        "AssistantMessageComponent"
    }
}

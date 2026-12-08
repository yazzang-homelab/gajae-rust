//! 문자열 선택지 목록 선택기(원본 `components/hook-selector.ts`의 `HookSelectorComponent`).
//!
//! 이식한 것: 제목(마크다운)·선택지 목록(가운데 맞춤 스크롤·`(n/m)` 표시)·안내 글·가속 키(`acceleratorMap`)·`initialIndex`·`maxVisible`·
//! 좌우 콜백·위/아래/`k`/`j`/Enter/취소 키, `ask` 도구가 쓰는 옵션들: 외곽선(`outline`)·포커스 줄바꿈(`wrapFocused`, `FocusAwareList`)·
//! 제목 스크롤(`scrollTitleRows`, `ScrollableTitle`: PgUp/PgDn/Ctrl+u/d)·인라인 입력창(`customInput`: 선택지 목록 아래에 `> ` 입력창을 열고
//! Enter가 제출, Esc가 목록으로 돌아감)·창 크기에 맞춘 줄 예산(`setLayoutBudget`).
//! 제한 시간 카운트다운(`timeout`; `tick`이 구동)·되묻기 입력(`clarificationInput`)·인라인 입력창의 Ctrl+G 외부 편집기 요청(`on_external_editor`)도 있다.
//! 제목 스크롤은 창 폭이 바뀌면 첫 줄의 원문 자리(`Markdown::render_with_viewport_anchors`)로 위치를 다시 찾는다.

use gjc_tui::autocomplete::AutocompleteProvider;
use gjc_tui::component::Component;
use gjc_tui::components::editor::{Editor, EditorTheme};
use gjc_tui::components::{DefaultTextStyle, Markdown, Spacer, Text, render_inline_markdown};
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, replace_tabs, truncate_to_width, visible_width, wrap_text_with_ansi};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use super::keybinding_matchers::{matches_app_external_editor, matches_app_interrupt, matches_select_cancel};
use super::countdown_timer::CountdownTimer;
use super::dynamic_border::DynamicBorder;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::{fg_fn, get_markdown_theme, get_select_list_theme, get_symbol_theme};

/// 인라인 입력창이 열렸는가(원본 `onInputModeChange`의 `custom_editor`/`selector`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputMode {
    Selector,
    CustomEditor,
    /// 되묻기 입력(원본 `clarification_editor`).
    ClarificationEditor,
}

/// 인라인 자유 입력(원본 `customInput`): 이 라벨의 선택지를 Enter로 고르면 목록 아래에 입력창이 열린다.
pub struct InlineInput {
    pub option_label: String,
    pub on_submit: Box<dyn FnMut(&str)>,
    /// 거짓이면 공백뿐인 글은 제출되지 않는다.
    pub allow_empty: bool,
}

pub struct HookSelectorOptions {
    pub initial_index: usize,
    pub max_visible: usize,
    pub help_text: Option<String>,
    /// 한 글자 가속 키(소문자) → 선택지 글.
    pub accelerator_map: Vec<(String, String)>,
    pub on_left: Option<Box<dyn FnMut()>>,
    pub on_right: Option<Box<dyn FnMut()>>,
    /// 목록을 `│ … │` 외곽선 상자로 그린다.
    pub outline: bool,
    /// 포커스한 선택지의 글을 여러 줄로 감아 다 보여 준다(나머지는 한 줄에 `…`로 자른다).
    pub wrap_focused: bool,
    /// 있으면 제목이 이 줄 수 안에서 스크롤된다(`▲ more`/`▼ more`).
    pub scroll_title_rows: Option<usize>,
    /// 인라인 입력창의 최대 높이(제목 스크롤 모드에서만 쓴다).
    pub inline_editor_max_height: Option<usize>,
    pub inline_autocomplete_max_visible: Option<usize>,
    /// 좁은 터미널: 입력창이 열려 있는 동안 제목·입력 사이 빈 줄을 뺀다.
    pub compact_inline_input: bool,
    pub on_input_mode_change: Option<Box<dyn FnMut(InputMode)>>,
    pub custom_input: Option<InlineInput>,
    /// 되묻기 입력(원본 `clarificationInput`): 심화 면접 질문의 "Ask about these choices" 칸이 같은 인라인 입력창을 연다.
    pub clarification_input: Option<InlineInput>,
    /// 제한 시간(ms; 원본 `timeout`). 제목에 `(Ns)`가 붙고, 다 되면 `on_timeout` 뒤에 지금 선택지를 고른다. 입력이 있으면 처음으로 되돌아가고
    /// 인라인 입력창이 열리면 영영 멈춘다. 시각은 `tick`이 구동한다.
    pub timeout_ms: Option<u64>,
    pub on_timeout: Option<Box<dyn FnMut()>>,
    /// 인라인 입력창에서 Ctrl+G(원본 `matchesAppExternalEditor`): 지금 입력글을 넘긴다. 외부 편집기를 돌린 뒤 `set_inline_text`로 결과를 돌려준다.
    pub on_external_editor: Option<Box<dyn FnMut(String)>>,
    /// 인라인 입력창의 `@`·`/` 자동완성(주 입력창과 같은 제공자).
    pub autocomplete_provider: Option<Rc<RefCell<dyn AutocompleteProvider>>>,
    /// 하드웨어 커서 모드(`showHardwareCursor`): 입력창이 커서 표지를 낸다.
    pub use_terminal_cursor: bool,
}

impl Default for HookSelectorOptions {
    fn default() -> Self {
        Self {
            initial_index: 0,
            max_visible: 12,
            help_text: None,
            accelerator_map: Vec::new(),
            on_left: None,
            on_right: None,
            outline: false,
            wrap_focused: false,
            scroll_title_rows: None,
            inline_editor_max_height: None,
            inline_autocomplete_max_visible: None,
            compact_inline_input: false,
            on_input_mode_change: None,
            custom_input: None,
            clarification_input: None,
            timeout_ms: None,
            on_timeout: None,
            on_external_editor: None,
            autocomplete_provider: None,
            use_terminal_cursor: false,
        }
    }
}

/// 제목 스크롤 상태(원본 `ScrollableTitle`).
struct TitleScroll {
    max_rows: usize,
    offset: usize,
    last_max_offset: usize,
    /// 직전에 그린 폭(바뀌면 앵커로 스크롤 위치를 다시 찾는다).
    last_width: Option<usize>,
}

/// 열려 있는 인라인 입력의 종류.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveInput {
    Custom,
    Clarification,
}

/// 제한 시간 카운트다운(원본 `CountdownTimer`와 그 콜백이 쓰는 칸).
struct Countdown {
    timer: CountdownTimer,
    /// 틱이 알려 준 새 남은 초(제목에 반영하면 비운다).
    seconds: Rc<Cell<Option<f64>>>,
    expired: Rc<Cell<bool>>,
}

pub struct HookSelector {
    title: Markdown,
    base_title: String,
    countdown: Option<Countdown>,
    on_timeout: Option<Box<dyn FnMut()>>,
    clock: Instant,
    clarification_input: Option<InlineInput>,
    active_input: Option<ActiveInput>,
    on_external_editor: Option<Box<dyn FnMut(String)>>,
    title_scroll: Option<TitleScroll>,
    options: Vec<String>,
    selected: usize,
    max_visible: usize,
    outline: bool,
    wrap_focused: bool,
    base_help: String,
    help: String,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
    accelerators: Vec<(String, String)>,
    on_left: Option<Box<dyn FnMut()>>,
    on_right: Option<Box<dyn FnMut()>>,
    custom_input: Option<InlineInput>,
    on_input_mode_change: Option<Box<dyn FnMut(InputMode)>>,
    inline_editor: Option<Editor>,
    inline_editor_max_height: Option<usize>,
    inline_autocomplete_max_visible: Option<usize>,
    compact_inline_input: bool,
    autocomplete_provider: Option<Rc<RefCell<dyn AutocompleteProvider>>>,
    use_terminal_cursor: bool,
}

fn editor_theme() -> EditorTheme {
    EditorTheme {
        border_color: Rc::new(|s: &str| theme().fg(ThemeColor::BorderMuted, s)),
        select_list: get_select_list_theme(),
        symbols: get_symbol_theme(),
        editor_padding_x: None,
        hint_style: Some(fg_fn(ThemeColor::Dim)),
    }
}

/// 원본 `OutlinedList`/`FocusAwareList.#wrapOutline`: 줄마다 `│ … │`를 두르고 위아래에 가로선.
fn wrap_outline(rows: &[String], width: usize) -> Vec<String> {
    let t = theme();
    let border = |s: &str| t.fg(ThemeColor::Border, s);
    let horizontal = border(&t.box_sharp().horizontal.repeat(width.max(1)));
    let inner = width.saturating_sub(2).max(1);
    let mut out = vec![horizontal.clone()];
    for line in rows {
        let fitted = truncate_to_width(&replace_tabs(line), inner, Ellipsis::Unicode, false);
        let pad = inner.saturating_sub(visible_width(&fitted));
        out.push(format!("{}{fitted}{}{}", border(t.box_sharp().vertical), padding(pad), border(t.box_sharp().vertical)));
    }
    out.push(horizontal);
    out
}

/// 원본 `FocusAwareList.#capFocusedSegments`.
fn cap_focused_segments(segments: Vec<String>, max_rows: usize, available_label_width: usize) -> Vec<String> {
    let rows = if segments.is_empty() { vec![String::new()] } else { segments };
    let budget = max_rows.max(1);
    if rows.len() <= budget {
        return rows;
    }
    if budget == 1 {
        return vec![truncate_to_width(&rows[0], available_label_width, Ellipsis::Unicode, false)];
    }
    if budget == 2 {
        let marker = truncate_to_width(&format!("… {} wrapped rows omitted …", rows.len() - 1), available_label_width, Ellipsis::Unicode, false);
        return vec![rows[0].clone(), marker];
    }
    let tail_rows = ((budget - 2) / 2).max(1);
    let head_rows = (budget - 1 - tail_rows).max(1);
    let omitted = (rows.len() as i64 - head_rows as i64 - tail_rows as i64).max(1);
    let marker = truncate_to_width(&format!("… {omitted} wrapped rows omitted …"), available_label_width, Ellipsis::Unicode, false);
    let mut out: Vec<String> = rows[..head_rows].to_vec();
    out.push(marker);
    out.extend(rows[rows.len() - tail_rows..].iter().cloned());
    out
}

impl HookSelector {
    pub fn new(title: &str, options: Vec<String>, on_select: Box<dyn FnMut(&str)>, on_cancel: Box<dyn FnMut()>, opts: HookSelectorOptions) -> Self {
        let style = DefaultTextStyle { color: Some(Rc::new(|t: &str| theme().fg(ThemeColor::Accent, t))), ..Default::default() };
        let selected = opts.initial_index.min(options.len().saturating_sub(1));
        let scroll_rows = opts.scroll_title_rows.map(|r| r.max(1));
        let base_help = opts.help_text.unwrap_or_else(|| "up/down navigate  enter select  esc cancel".to_string());
        let clock = Instant::now();
        let countdown = opts.timeout_ms.filter(|t| *t > 0).map(|timeout| {
            let seconds = Rc::new(Cell::new(None));
            let expired = Rc::new(Cell::new(false));
            let (on_tick, on_expire) = (seconds.clone(), expired.clone());
            let timer = CountdownTimer::new(timeout as f64, 0.0, None, Box::new(move |s| on_tick.set(Some(s))), Box::new(move || on_expire.set(true)));
            Countdown { timer, seconds, expired }
        });
        let mut this = Self {
            title: Markdown::new(title, 1, 0, get_markdown_theme(), Some(style), 2),
            base_title: title.to_string(),
            countdown,
            on_timeout: opts.on_timeout,
            clock,
            clarification_input: opts.clarification_input,
            active_input: None,
            on_external_editor: opts.on_external_editor,
            title_scroll: scroll_rows.map(|max_rows| TitleScroll { max_rows, offset: 0, last_max_offset: 0, last_width: None }),
            options,
            selected,
            max_visible: opts.max_visible.max(if scroll_rows.is_none() { 3 } else { 1 }),
            outline: opts.outline,
            wrap_focused: opts.wrap_focused,
            help: base_help.clone(),
            base_help,
            on_select,
            on_cancel,
            accelerators: opts.accelerator_map,
            on_left: opts.on_left,
            on_right: opts.on_right,
            custom_input: opts.custom_input,
            on_input_mode_change: opts.on_input_mode_change,
            inline_editor: None,
            inline_editor_max_height: opts.inline_editor_max_height.map(|h| h.max(1)),
            inline_autocomplete_max_visible: opts.inline_autocomplete_max_visible.map(|v| v.max(3)),
            compact_inline_input: opts.compact_inline_input,
            autocomplete_provider: opts.autocomplete_provider,
            use_terminal_cursor: opts.use_terminal_cursor,
        };
        this.apply_countdown_title();
        this
    }

    fn now_ms(&self) -> f64 {
        self.clock.elapsed().as_millis() as f64
    }

    /// 카운트다운이 알려 준 남은 초를 제목에 붙인다(원본 `setText("제목 (Ns)", false)`: 스크롤 위치는 그대로). 바뀌었으면 참.
    fn apply_countdown_title(&mut self) -> bool {
        let Some(seconds) = self.countdown.as_ref().and_then(|c| c.seconds.take()) else { return false };
        let text = format!("{} ({}s)", self.base_title, seconds as i64);
        self.title.set_text(&text);
        true
    }

    /// 카운트다운을 구동한다(주 루프가 짬짬이 부른다). 제목이 바뀌었거나 시간이 다 돼 선택이 일어났으면 참(다시 그려야 한다).
    pub fn tick(&mut self) -> bool {
        let now = self.now_ms();
        let Some(countdown) = self.countdown.as_mut() else { return false };
        countdown.timer.advance(now);
        let expired = countdown.expired.get();
        let mut changed = self.apply_countdown_title();
        if expired {
            self.countdown = None;
            if let Some(f) = self.on_timeout.as_mut() {
                f();
            }
            // 시간이 다 되면 지금 선택지를 고른다(없으면 취소).
            match self.options.get(self.selected).cloned() {
                Some(option) => (self.on_select)(&option),
                None => (self.on_cancel)(),
            }
            changed = true;
        }
        changed
    }

    /// 외부 편집기가 돌려준 글을 인라인 입력창에 넣는다(원본 `editor.setText(result)`).
    pub fn set_inline_text(&mut self, text: &str) {
        if let Some(editor) = self.inline_editor.as_mut() {
            editor.set_text(text);
        }
    }

    pub fn has_active_inline_input(&self) -> bool {
        self.inline_editor.is_some()
    }

    /// 처음부터 인라인 입력창이 열린 채로 보인다(원격이 기타로 넘긴 질문; 모드 변경을 알리지 않는다).
    pub fn start_input_mode(&mut self) {
        self.enter_input_mode(false, ActiveInput::Custom);
    }

    /// 처음부터 되묻기 입력창이 열린 채로 보인다.
    pub fn start_clarification_mode(&mut self) {
        self.enter_input_mode(false, ActiveInput::Clarification);
    }

    /// 창 크기가 바뀐 뒤 제목·목록 줄 예산을 다시 준다(원본 `setLayoutBudget`; 제목 스크롤 모드에서만). 제목 스크롤 위치·선택지 포커스·입력창은 그대로다.
    pub fn set_layout_budget(&mut self, max_visible: usize, scroll_title_rows: usize, inline_editor_max_height: Option<usize>, inline_autocomplete_max_visible: Option<usize>, compact_inline_input: bool) {
        let Some(scroll) = self.title_scroll.as_mut() else { return };
        let rows = scroll_title_rows.max(1);
        let was_at_bottom = scroll.last_max_offset > 0 && scroll.offset >= scroll.last_max_offset;
        scroll.max_rows = rows;
        if was_at_bottom {
            scroll.offset = usize::MAX / 2;
        }
        self.max_visible = max_visible.max(1);
        self.inline_editor_max_height = inline_editor_max_height.map(|h| h.max(1));
        self.inline_autocomplete_max_visible = inline_autocomplete_max_visible.map(|v| v.max(3));
        self.compact_inline_input = compact_inline_input;
        let compact_provider = self.compact_inline_input;
        let provider = if compact_provider { None } else { self.autocomplete_provider.clone() };
        let (max_height, max_visible) = (self.inline_editor_max_height, self.inline_autocomplete_max_visible);
        if let Some(editor) = self.inline_editor.as_mut() {
            editor.set_max_height(max_height);
            if let Some(v) = max_visible {
                editor.set_autocomplete_max_visible(v);
            }
            editor.set_autocomplete_provider(provider);
        }
    }

    /// 제목 스크롤(원본 `ScrollableTitle.render`).
    fn render_title(&mut self, width: usize) -> Vec<String> {
        let Some(scroll) = self.title_scroll.as_mut() else { return self.title.render(width) };
        let was_at_bottom = scroll.last_max_offset > 0 && scroll.offset >= scroll.last_max_offset;
        let lines = match scroll.last_width {
            Some(previous_width) if previous_width != width => {
                // 폭이 바뀌었다: 이전 폭에서 첫 줄에 있던 원문 자리(앵커)가 새 폭에서 어느 줄인지 찾아 거기로 스크롤한다(원본 `ScrollableTitle.render`).
                let (previous_lines, anchors) = self.title.render_with_viewport_anchors(previous_width);
                let at = scroll.offset.min(previous_lines.len().saturating_sub(1));
                let anchor = anchors.get(at).copied().flatten().or_else(|| anchors.iter().skip(at + 1).find_map(|a| *a)).or_else(|| anchors.iter().take(at).rev().find_map(|a| *a));
                let (lines, reflowed) = self.title.render_with_viewport_anchors(width);
                if let Some(anchor) = anchor
                    && let Some(line) = reflowed.iter().position(|a| a.is_some_and(|a| a.grapheme_start <= anchor.grapheme_start && anchor.grapheme_start < a.grapheme_end))
                {
                    scroll.offset = line;
                }
                lines
            }
            _ => self.title.render(width),
        };
        scroll.last_width = Some(width);
        let max_rows = scroll.max_rows;
        if lines.len() <= max_rows {
            scroll.last_max_offset = 0;
            scroll.offset = 0;
            return lines;
        }
        if max_rows < 3 {
            let max_offset = lines.len() - max_rows;
            scroll.last_max_offset = max_offset;
            scroll.offset = scroll.offset.min(max_offset);
            return lines[scroll.offset..scroll.offset + max_rows].to_vec();
        }
        if was_at_bottom {
            // 앞서 바닥에 닿았던 것을 지표를 다시 셈하기 전에 다시 붙인다(타이머 다시 그리기가 낡은 `▼ more`를 되살리지 않게).
            scroll.offset = lines.len().saturating_sub(max_rows - 1);
        }
        let (mut show_top, mut show_bottom) = (scroll.offset > 0, !was_at_bottom);
        let mut content_rows = 1;
        let mut max_offset = 0;
        for _ in 0..4 {
            content_rows = max_rows.saturating_sub(usize::from(show_top) + usize::from(show_bottom)).max(1);
            max_offset = lines.len().saturating_sub(content_rows);
            scroll.offset = scroll.offset.min(max_offset);
            let (next_top, next_bottom) = (scroll.offset > 0, scroll.offset + content_rows < lines.len());
            if next_top == show_top && next_bottom == show_bottom {
                break;
            }
            show_top = next_top;
            show_bottom = next_bottom;
        }
        scroll.last_max_offset = max_offset;
        let t = theme();
        let mut result = Vec::new();
        if show_top {
            result.push(t.fg(ThemeColor::Dim, &truncate_to_width("▲ more", width, Ellipsis::Unicode, false)));
        }
        result.extend(lines[scroll.offset..(scroll.offset + content_rows).min(lines.len())].iter().cloned());
        if show_bottom {
            result.push(t.fg(ThemeColor::Dim, &truncate_to_width("▼ more", width, Ellipsis::Unicode, false)));
        }
        result.truncate(max_rows);
        result
    }

    fn scroll_title_by(&mut self, rows: i64) {
        if let Some(scroll) = self.title_scroll.as_mut() {
            let next = (scroll.offset as i64 + rows).clamp(0, scroll.last_max_offset as i64) as usize;
            scroll.offset = next;
        }
    }

    /// 목록 줄(원본 `#updateList`의 기존 분기).
    fn list_lines(&self) -> Vec<String> {
        let t = theme();
        let n = self.options.len();
        let start = (self.selected as i64 - (self.max_visible / 2) as i64).min(n as i64 - self.max_visible as i64).max(0) as usize;
        let end = (start + self.max_visible).min(n);
        let md = get_markdown_theme();
        let mut lines = Vec::new();
        for i in start..end {
            let selected = i == self.selected;
            let color = if selected { ThemeColor::Accent } else { ThemeColor::Text };
            let t2 = t.clone();
            let label = render_inline_markdown(&self.options[i], &md, Some(Rc::new(move |s: &str| t2.fg(color, s))));
            let prefix = if selected { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            lines.push(format!("{prefix}{label}"));
        }
        if start > 0 || end < n {
            lines.push(t.fg(ThemeColor::Dim, &format!("  ({}/{})", self.selected + 1, n)));
        }
        lines
    }

    /// 원본 `FocusAwareList.render`: 포커스한 선택지만 여러 줄로 감고, 줄 예산 안에서 앞뒤 선택지를 채운다.
    fn focus_aware_lines(&self, width: usize) -> Vec<String> {
        if self.options.is_empty() {
            return if self.outline { wrap_outline(&[], width) } else { Vec::new() };
        }
        let t = theme();
        let md = get_markdown_theme();
        let max_rows = self.max_visible.max(1);
        let inner_width = if self.outline { width.saturating_sub(2).max(1) } else { width.max(1) };
        let styled_prefix = t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor")));
        let prefix_width = visible_width(&styled_prefix);
        let continuation = " ".repeat(prefix_width);
        let label_width = inner_width.saturating_sub(prefix_width).max(1);
        let t2 = t.clone();
        let focused_label = render_inline_markdown(&self.options[self.selected], &md, Some(Rc::new(move |s: &str| t2.fg(ThemeColor::Accent, s))));
        let wrapped = wrap_text_with_ansi(&focused_label, label_width);
        let total = self.options.len();
        let must_compact = wrapped.len() > max_rows;
        let must_mark = wrapped.len() < max_rows && wrapped.len() + total - 1 > max_rows;
        let marker_slot = usize::from((must_compact || must_mark) && total > 1);
        let focused_budget = max_rows.saturating_sub(marker_slot).max(1);
        let focused = cap_focused_segments(wrapped, focused_budget, label_width);
        let focused_rows = focused.len().max(1);
        let sibling_budget = max_rows.saturating_sub(focused_rows).saturating_sub(marker_slot);
        let available_above = self.selected;
        let available_below = total - self.selected - 1;
        let mut above = available_above.min(sibling_budget / 2);
        let mut below = available_below.min(sibling_budget - above);
        let unused_below = sibling_budget - above - below;
        if unused_below > 0 {
            above = available_above.min(above + unused_below);
        }
        let unused_above = sibling_budget - above - below;
        if unused_above > 0 {
            below = available_below.min(below + unused_above);
        }
        let start = self.selected - above;
        let end = self.selected + below + 1;
        let mut rows: Vec<String> = Vec::new();
        for i in start..end {
            if i == self.selected {
                for (r, segment) in focused.iter().enumerate() {
                    rows.push(if r == 0 { format!("{styled_prefix}{segment}") } else { format!("{continuation}{segment}") });
                }
            } else {
                let t3 = t.clone();
                let label = render_inline_markdown(&self.options[i], &md, Some(Rc::new(move |s: &str| t3.fg(ThemeColor::Text, s))));
                rows.push(format!("  {}", truncate_to_width(&label, label_width, Ellipsis::Unicode, false)));
            }
        }
        if (start > 0 || end < total) && rows.len() < max_rows {
            rows.push(t.fg(ThemeColor::Dim, &format!("  ({}/{total})", self.selected + 1)));
        }
        if self.outline { wrap_outline(&rows, width) } else { rows }
    }

    /// 인라인 입력창을 연다. `notify`면 `onInputModeChange`를 부른다(이미 입력 단계에서 시작하는 선택기는 알리지 않는다).
    fn enter_input_mode(&mut self, notify: bool, input: ActiveInput) {
        if self.inline_editor.is_some() {
            return;
        }
        self.active_input = Some(input);
        if notify && let Some(f) = self.on_input_mode_change.as_mut() {
            f(if input == ActiveInput::Clarification { InputMode::ClarificationEditor } else { InputMode::CustomEditor });
        }
        // 입력창이 열리면 카운트다운은 영영 멈춘다(원본: 사용자가 입력 중이니 별도 입력창에는 시간 제한이 없던 것과 같게).
        if self.countdown.take().is_some() {
            self.title.set_text(&self.base_title.clone());
        }
        let mut editor = Editor::new(editor_theme());
        editor.set_border_visible(false);
        editor.set_prompt_gutter(Some("> "));
        editor.disable_submit = true;
        editor.set_max_height(self.inline_editor_max_height);
        if let Some(v) = self.inline_autocomplete_max_visible {
            editor.set_autocomplete_max_visible(v);
        }
        // 하드웨어 커서 모드일 때만 입력창에 포커스를 준다(커서 표지가 입력 자리에 선다).
        editor.focused = self.use_terminal_cursor;
        editor.set_use_terminal_cursor(self.use_terminal_cursor);
        if let Some(provider) = &self.autocomplete_provider
            && !self.compact_inline_input
        {
            editor.set_autocomplete_provider(Some(provider.clone()));
        }
        self.inline_editor = Some(editor);
        self.help = if self.title_scroll.is_none() {
            "enter submit  esc back to options  ctrl+g external editor".to_string()
        } else {
            "enter submit  esc back to options  ctrl+g external editor  PgUp/PgDn: question · Wheel: transcript".to_string()
        };
    }

    fn exit_input_mode(&mut self) {
        if self.inline_editor.take().is_none() {
            return;
        }
        self.active_input = None;
        if let Some(f) = self.on_input_mode_change.as_mut() {
            f(InputMode::Selector);
        }
        self.help = self.base_help.clone();
    }

    /// 인라인 입력창이 열려 있는 동안의 키(원본 `#handleInputModeKey`).
    fn handle_input_mode_key(&mut self, data: &str) {
        // 자동완성 목록이 열려 있으면 모든 키가 입력창 몫이다(제안을 고르거나 닫는다).
        if self.inline_editor.as_ref().is_some_and(Editor::is_autocomplete_open) {
            if let Some(editor) = self.inline_editor.as_mut() {
                editor.handle_input(data);
            }
            return;
        }
        // Esc는 대화상자를 닫지 않고 선택지로 돌아간다(질문 맥락을 잃지 않게).
        if matches_key(data, "escape") || matches_app_interrupt(data) {
            self.exit_input_mode();
            return;
        }
        if matches_app_external_editor(data) {
            let text = self.inline_editor.as_ref().map(Editor::get_expanded_text).unwrap_or_default();
            if let Some(f) = self.on_external_editor.as_mut() {
                f(text);
            }
            return;
        }
        // A bare LF is the newline chord (Ctrl+J, Shift+Enter→LF terminal mappings, #7812).
        if !gjc_tui::is_bare_line_feed(data) && (matches_key(data, "enter") || matches_key(data, "return")) {
            let text = self.inline_editor.as_ref().map(Editor::get_expanded_text).unwrap_or_default();
            let input = if self.active_input == Some(ActiveInput::Clarification) { self.clarification_input.as_mut() } else { self.custom_input.as_mut() };
            if input.as_ref().is_some_and(|c| !c.allow_empty) && text.trim().is_empty() {
                return;
            }
            if let Some(input) = input {
                (input.on_submit)(&text);
            }
            return;
        }
        if let Some(editor) = self.inline_editor.as_mut() {
            editor.handle_input(data);
        }
    }

    fn compact_spacing(&self) -> bool {
        self.inline_editor.is_some() && self.compact_inline_input
    }
}

impl Component for HookSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let compact = self.compact_spacing();
        let spacer = usize::from(!compact);
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(Spacer::new(1).render(width));
        out.extend(self.render_title(width));
        out.extend(Spacer::new(spacer).render(width));
        if self.wrap_focused {
            out.extend(self.focus_aware_lines(width));
        } else if self.outline {
            out.extend(wrap_outline(&self.list_lines(), width));
        } else {
            for l in self.list_lines() {
                out.extend(Text::new(l, 1, 0, None).render(width));
            }
        }
        if let Some(editor) = self.inline_editor.as_mut() {
            if !self.compact_inline_input {
                out.extend(Spacer::new(1).render(width));
            }
            out.extend(editor.render(width));
        }
        out.extend(Spacer::new(spacer).render(width));
        out.extend(Text::new(theme().fg(ThemeColor::Dim, &self.help), 1, 0, None).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        // 어떤 입력이든 카운트다운을 처음으로 되돌린다.
        let now = self.now_ms();
        if let Some(c) = self.countdown.as_mut() {
            c.timer.reset(now);
        }
        self.apply_countdown_title();
        let editor_menu_open = self.inline_editor.as_ref().is_some_and(Editor::is_autocomplete_open);
        if let Some(scroll) = &self.title_scroll
            && !editor_menu_open
        {
            let page = scroll.max_rows.saturating_sub(2).max(1) as i64;
            if matches_key(data, "pageUp") {
                self.scroll_title_by(-page);
                return true;
            }
            if matches_key(data, "pageDown") {
                self.scroll_title_by(page);
                return true;
            }
            if self.inline_editor.is_none() && matches_key(data, "ctrl+u") {
                self.scroll_title_by(-page);
                return true;
            }
            if self.inline_editor.is_none() && matches_key(data, "ctrl+d") {
                self.scroll_title_by(page);
                return true;
            }
        }
        if self.inline_editor.is_some() {
            self.handle_input_mode_key(data);
            return true;
        }
        let lower = data.to_lowercase();
        if let Some((_, option)) = self.accelerators.iter().find(|(k, _)| *k == lower)
            && self.options.contains(option)
        {
            let option = option.clone();
            (self.on_select)(&option);
            return true;
        }
        if matches_key(data, "up") || data == "k" {
            self.selected = self.selected.saturating_sub(1);
        } else if matches_key(data, "down") || data == "j" {
            self.selected = (self.selected + 1).min(self.options.len().saturating_sub(1));
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            if let Some(selected) = self.options.get(self.selected).cloned() {
                if self.custom_input.as_ref().is_some_and(|c| c.option_label == selected) {
                    self.enter_input_mode(true, ActiveInput::Custom);
                    return true;
                }
                if self.clarification_input.as_ref().is_some_and(|c| c.option_label == selected) {
                    self.enter_input_mode(true, ActiveInput::Clarification);
                    return true;
                }
                (self.on_select)(&selected);
            }
        } else if matches_key(data, "left") {
            if let Some(f) = self.on_left.as_mut() {
                f();
            }
        } else if matches_key(data, "right") {
            if let Some(f) = self.on_right.as_mut() {
                f();
            }
        } else if matches_select_cancel(data) {
            (self.on_cancel)();
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "HookSelectorComponent"
    }
}

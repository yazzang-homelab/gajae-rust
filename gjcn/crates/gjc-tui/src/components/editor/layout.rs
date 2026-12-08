//! 편집기 배치와 그리기(원본 `editor.ts`의 `layoutText`·`render`·커서 그리기 보조).

use super::wrap::{TextChunk, word_wrap_line};
use super::*;
use crate::utils::{is_printable_ascii, padding, slice_by_column, visible_width};

/// 배치된 시각 줄 하나.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutLine {
    pub text: String,
    pub visible_width: usize,
    pub logical_line: usize,
    pub has_cursor: bool,
    /// `text` 안의 커서 바이트 위치.
    pub cursor_pos: Option<usize>,
}

pub(super) struct WrappedLine {
    pub chunks: Vec<TextChunk>,
    pub width: usize,
}

/// Struct-field layout cache (direct field comparison without `options_key` string allocation, `#8241`).
pub(super) struct LayoutCache {
    doc_version: u64,
    content_width: usize,
    border_visible: bool,
    border_style: EditorBorderStyle,
    closed_border_box: bool,
    input_prefix: Option<String>,
    input_prefix_width: usize,
    placeholder: Option<String>,
    prompt_gutter: Option<String>,
    use_terminal_cursor: bool,
    cursor_override: Option<String>,
    cursor_override_width: Option<usize>,
    autocomplete_state: Option<AutocompleteMode>,
    autocomplete_prefix: String,
    autocomplete_hint: Option<String>,
    cursor_line: usize,
    cursor_col: usize,
    lines: Vec<LayoutLine>,
    line_starts: Vec<usize>,
    line_counts: Vec<usize>,
}

fn layout_line(text: &str, logical_line: usize, has_cursor: bool, cursor_pos: Option<usize>) -> LayoutLine {
    LayoutLine { text: text.to_string(), visible_width: visible_width(text), logical_line, has_cursor, cursor_pos }
}

impl Editor {
    pub(super) fn wrapped_line(&self, line_index: usize, content_width: usize) -> WrappedLine {
        let line = self.line(line_index);
        let width = if is_printable_ascii(line) { line.len() } else { visible_width(line) };
        let chunks = if width <= content_width { vec![TextChunk { text: line.to_string(), start_index: 0, end_index: line.len() }] } else { word_wrap_line(line, content_width) };
        WrappedLine { chunks, width }
    }

    /// 시각 줄 → 논리 위치 대응표.
    pub(super) fn build_visual_line_map(&self, width: usize) -> Vec<VisualLine> {
        let mut out = Vec::new();
        for i in 0..self.state.lines.len() {
            let line = self.line(i);
            let wrapped = self.wrapped_line(i, width);
            if line.is_empty() {
                out.push(VisualLine { logical_line: i, start_col: 0, length: 0 });
            } else if wrapped.width <= width {
                out.push(VisualLine { logical_line: i, start_col: 0, length: line.len() });
            } else {
                for c in &wrapped.chunks {
                    out.push(VisualLine { logical_line: i, start_col: c.start_index, length: c.end_index - c.start_index });
                }
            }
        }
        out
    }

    pub(super) fn find_current_visual_line(&self, visual_lines: &[VisualLine]) -> usize {
        for (i, vl) in visual_lines.iter().enumerate() {
            if vl.logical_line == self.state.cursor_line {
                let col_in_segment = self.state.cursor_col as i64 - vl.start_col as i64;
                let is_last_segment = i == visual_lines.len() - 1 || visual_lines[i + 1].logical_line != vl.logical_line;
                if col_in_segment >= 0 && (col_in_segment < vl.length as i64 || (is_last_segment && col_in_segment <= vl.length as i64)) {
                    return i;
                }
            }
        }
        visual_lines.len().saturating_sub(1)
    }

    pub(super) fn build_logical_line(&self, line_index: usize, content_width: usize) -> Vec<LayoutLine> {
        let line = self.line(line_index);
        let is_current = line_index == self.state.cursor_line;
        let wrapped = self.wrapped_line(line_index, content_width);
        if wrapped.width <= content_width {
            return vec![layout_line(line, line_index, is_current, is_current.then_some(self.state.cursor_col))];
        }
        let mut out = Vec::new();
        let chunks = &wrapped.chunks;
        for (chunk_index, chunk) in chunks.iter().enumerate() {
            let cursor_pos = self.state.cursor_col;
            let is_last_chunk = chunk_index == chunks.len() - 1;
            let mut has_cursor_in_chunk = false;
            let mut adjusted = 0usize;
            if is_current {
                if is_last_chunk {
                    has_cursor_in_chunk = cursor_pos >= chunk.start_index;
                    adjusted = cursor_pos.saturating_sub(chunk.start_index);
                } else {
                    has_cursor_in_chunk = cursor_pos >= chunk.start_index && cursor_pos < chunk.end_index;
                    if has_cursor_in_chunk {
                        adjusted = (cursor_pos - chunk.start_index).min(chunk.text.len());
                    }
                }
            }
            if !has_cursor_in_chunk {
                out.push(layout_line(&chunk.text, line_index, false, None));
                continue;
            }
            let mut display_chunk_text = chunk.text.clone();
            let mut display_cursor_pos = adjusted;
            if display_cursor_pos > display_chunk_text.len() {
                // 줄바꿈에서 잘려 나간 뒤쪽 공백 위에 커서가 있다(UTF-16 단위 개수로 센다).
                let hidden_slice = &self.line(line_index)[chunk.start_index + chunk.text.len()..cursor_pos];
                let mut hidden_ws = utf16_len(hidden_slice);
                let chunk_width = visible_width(&display_chunk_text);
                if chunk_width + hidden_ws <= content_width {
                    display_chunk_text.push_str(&padding(hidden_ws));
                    display_cursor_pos = display_chunk_text.len();
                } else {
                    out.push(layout_line(&display_chunk_text, line_index, false, None));
                    hidden_ws -= content_width.saturating_sub(chunk_width).min(hidden_ws);
                    while hidden_ws > content_width {
                        out.push(layout_line(&padding(content_width), line_index, false, None));
                        hidden_ws -= content_width;
                    }
                    display_chunk_text = padding(hidden_ws);
                    display_cursor_pos = hidden_ws;
                }
            }
            out.push(layout_line(&display_chunk_text, line_index, true, Some(display_cursor_pos)));
        }
        out
    }

    fn matches_layout_cache(&self, cache: &LayoutCache, content_width: usize, autocomplete_hint: Option<&str>) -> bool {
        cache.doc_version == self.doc_version
            && cache.content_width == content_width
            && cache.border_visible == self.border_visible
            && cache.border_style == self.border_style
            && cache.closed_border_box == self.closed_border_box
            && cache.input_prefix == self.input_prefix
            && cache.input_prefix_width == self.input_prefix_width
            && cache.placeholder == self.placeholder
            && cache.prompt_gutter == self.prompt_gutter
            && cache.use_terminal_cursor == self.use_terminal_cursor
            && cache.cursor_override == self.cursor_override
            && cache.cursor_override_width == self.cursor_override_width
            && cache.autocomplete_state == self.autocomplete_state
            && cache.autocomplete_prefix == self.autocomplete_prefix
            && cache.autocomplete_hint.as_deref() == autocomplete_hint
    }

    fn replace_cached_logical_line(&self, cache: &mut LayoutCache, line_index: usize, content_width: usize) {
        if line_index >= self.state.lines.len() || line_index >= cache.line_starts.len() {
            return;
        }
        let start = cache.line_starts[line_index];
        let old_count = cache.line_counts[line_index];
        let replacement = self.build_logical_line(line_index, content_width);
        let new_count = replacement.len();
        cache.lines.splice(start..start + old_count, replacement);
        cache.line_counts[line_index] = new_count;
        if new_count != old_count {
            let delta = new_count as isize - old_count as isize;
            for next_start in &mut cache.line_starts[line_index + 1..] {
                *next_start = (*next_start as isize + delta) as usize;
            }
        }
    }

    /// 글 전체를 시각 줄로 배치한다(구조체 필드 비교 기반 레이아웃 캐시 #8241).
    pub fn layout_text(&self, content_width: usize) -> Vec<LayoutLine> {
        let autocomplete_hint = self.autocomplete_list.as_ref().and_then(|l| l.selected_item()).and_then(|i| i.hint.as_deref());
        {
            let mut slot = self.layout_cache.borrow_mut();
            if let Some(cache) = slot.as_mut()
                && self.matches_layout_cache(cache, content_width, autocomplete_hint)
            {
                if cache.cursor_line == self.state.cursor_line && cache.cursor_col == self.state.cursor_col {
                    return cache.lines.clone();
                }
                let prev_line = cache.cursor_line;
                self.replace_cached_logical_line(cache, prev_line, content_width);
                if self.state.cursor_line != prev_line {
                    self.replace_cached_logical_line(cache, self.state.cursor_line, content_width);
                }
                cache.cursor_line = self.state.cursor_line;
                cache.cursor_col = self.state.cursor_col;
                return cache.lines.clone();
            }
        }

        let mut lines = Vec::new();
        let mut line_starts = Vec::with_capacity(self.state.lines.len().max(1));
        let mut line_counts = Vec::with_capacity(self.state.lines.len().max(1));
        if self.state.lines.is_empty() || (self.state.lines.len() == 1 && self.state.lines[0].is_empty()) {
            line_starts.push(0);
            line_counts.push(1);
            lines.push(layout_line("", 0, true, Some(0)));
        } else {
            for i in 0..self.state.lines.len() {
                line_starts.push(lines.len());
                let built = self.build_logical_line(i, content_width);
                line_counts.push(built.len());
                lines.extend(built);
            }
        }
        *self.layout_cache.borrow_mut() = Some(LayoutCache {
            doc_version: self.doc_version,
            content_width,
            border_visible: self.border_visible,
            border_style: self.border_style,
            closed_border_box: self.closed_border_box,
            input_prefix: self.input_prefix.clone(),
            input_prefix_width: self.input_prefix_width,
            placeholder: self.placeholder.clone(),
            prompt_gutter: self.prompt_gutter.clone(),
            use_terminal_cursor: self.use_terminal_cursor,
            cursor_override: self.cursor_override.clone(),
            cursor_override_width: self.cursor_override_width,
            autocomplete_state: self.autocomplete_state,
            autocomplete_prefix: self.autocomplete_prefix.clone(),
            autocomplete_hint: autocomplete_hint.map(str::to_string),
            cursor_line: self.state.cursor_line,
            cursor_col: self.state.cursor_col,
            lines: lines.clone(),
            line_starts,
            line_counts,
        });
        lines
    }

    // ───────── 폭 계산 ─────────

    pub(super) fn editor_padding_x(&self) -> usize {
        self.padding_x_override.or(self.theme.editor_padding_x).unwrap_or(2)
    }

    pub(super) fn horizontal_chrome_width(&self, padding_x: usize) -> usize {
        if self.border_visible { padding_x + 1 } else { 0 }
    }

    pub(super) fn prompt_gutter_width(&self, width: usize, padding_x: usize) -> usize {
        let Some(g) = self.prompt_gutter.as_ref().filter(|_| !self.border_visible) else { return 0 };
        let chrome = 2 * self.horizontal_chrome_width(padding_x);
        let available = width.saturating_sub(chrome);
        visible_width(g).min(available)
    }

    /// (첫 줄 글, 이어지는 줄 글, 폭). 테두리가 보이거나 폭이 0이면 없다.
    pub(super) fn prompt_gutter_parts(&self, width: usize, padding_x: usize) -> Option<(String, String, usize)> {
        let g = self.prompt_gutter.as_ref().filter(|g| !g.is_empty() && !self.border_visible)?;
        let w = self.prompt_gutter_width(width, padding_x);
        if w == 0 {
            return None;
        }
        Some((slice_by_column(g, 0, w, true), padding(w), w))
    }

    pub(super) fn content_width(&self, width: usize, padding_x: usize) -> usize {
        let chrome = 2 * self.horizontal_chrome_width(padding_x);
        width.saturating_sub(chrome).saturating_sub(self.prompt_gutter_width(width, padding_x))
    }

    pub(super) fn layout_width(&self, width: usize, padding_x: usize) -> usize {
        let content = self.content_width(width, padding_x);
        let reserve = usize::from(self.border_visible && padding_x == 0);
        content.saturating_sub(reserve).max(1)
    }

    pub(super) fn visible_content_height(&self, content_lines: usize) -> usize {
        match self.max_height {
            None => content_lines,
            Some(h) => {
                let chrome = if self.border_visible { 2 } else { 0 };
                h.saturating_sub(chrome).max(1)
            }
        }
    }

    /// 위 테두리 내용에 쓸 수 있는 폭(오른쪽 여백·테두리·안쪽 여백 제외).
    pub fn get_top_border_available_width(&self, terminal_width: usize) -> usize {
        let right_gutter = self.right_gutter_width.min(terminal_width.saturating_sub(1));
        let render_width = terminal_width.saturating_sub(right_gutter).max(1);
        let border_width = self.horizontal_chrome_width(self.editor_padding_x());
        render_width.saturating_sub(border_width * 2)
    }

    pub(super) fn styled_input_cursor(&self) -> (String, usize) {
        let c = &self.theme.symbols.input_cursor;
        (format!("\x1b[5m{c}\x1b[0m"), visible_width(c))
    }

    pub(super) fn update_scroll_offset(&mut self, layout_lines: &[LayoutLine], visible_height: usize) {
        if layout_lines.len() <= visible_height {
            self.scroll_offset = 0;
            return;
        }
        let cursor_line = layout_lines.iter().position(|l| l.has_cursor).unwrap_or(layout_lines.len().saturating_sub(1));
        if cursor_line < self.scroll_offset {
            self.scroll_offset = cursor_line;
        } else if cursor_line >= self.scroll_offset + visible_height {
            self.scroll_offset = cursor_line + 1 - visible_height;
        }
        let max_offset = layout_lines.len().saturating_sub(visible_height);
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }

    /// 글 끝 커서를 폭 한계 안에 그린다(마지막 자소를 강조하거나 내장 커서를 쓴다).
    pub(super) fn render_end_of_line_cursor_at_width_limit(&self, before: &str, marker: &str, max_width: usize, replacement: Option<(String, usize)>) -> (String, usize) {
        let last_grapheme = graphemes_str(before).last();
        let last_grapheme_width = last_grapheme.map_or(0, visible_width);
        let built_in = self.styled_input_cursor();
        let fallback = match last_grapheme {
            Some(g) => (format!("\x1b[7m{g}\x1b[0m"), last_grapheme_width),
            None => built_in.clone(),
        };
        let clamp = |candidate: &(String, usize)| -> (String, usize) {
            let mut text = slice_by_column(&candidate.0, 0, max_width, true);
            let mut width = visible_width(&text);
            if width > max_width {
                text = String::new();
                width = 0;
            }
            (text, width)
        };
        let has_replacement = replacement.is_some();
        let mut clamped = clamp(replacement.as_ref().unwrap_or(&fallback));
        if has_replacement && clamped.1 == 0 {
            clamped = clamp(&fallback);
        }
        if last_grapheme.is_some() && clamped.1 == 0 {
            clamped = clamp(&built_in);
        }
        let replaced_span_width = max_width.min(last_grapheme_width.max(clamped.1));
        let prefix_width = max_width.saturating_sub(replaced_span_width);
        let before_prefix = slice_by_column(before, 0, prefix_width, true);
        let replacement_pad = padding(replaced_span_width.saturating_sub(clamped.1));
        (format!("{before_prefix}{replacement_pad}{}{marker}", clamped.0), visible_width(&before_prefix) + replaced_span_width)
    }

    /// 터미널 커서 표지를 끼운다. 폭이 꽉 찼으면 마지막 보이는 자소 앞에 둔다.
    pub(super) fn render_terminal_cursor_marker(text: &str, marker: &str, max_width: usize) -> String {
        if marker.is_empty() {
            return text.to_string();
        }
        if visible_width(text) < max_width {
            return format!("{text}{marker}");
        }
        let mut insert_at = text.len();
        let mut offset = 0usize;
        for g in graphemes_str(text) {
            if visible_width(g) > 0 {
                insert_at = offset;
            }
            offset += g.len();
        }
        format!("{}{marker}{}", &text[..insert_at], &text[insert_at..])
    }

    /// 선택된 자동완성 항목의 힌트, 없으면 제공자의 인라인 힌트.
    pub(super) fn inline_hint(&mut self) -> Option<String> {
        if self.autocomplete_state.is_some()
            && let Some(list) = &self.autocomplete_list
        {
            return list.selected_item().and_then(|i| i.hint.clone());
        }
        let provider = self.autocomplete_provider.clone()?;
        let lines = self.state.lines.clone();
        provider.borrow_mut().get_inline_hint(&lines, self.state.cursor_line, self.state.cursor_col)
    }
}


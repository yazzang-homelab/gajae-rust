//! `Editor::render`(원본 `editor.ts`의 `render`).

use super::*;
use crate::component::CURSOR_MARKER;
use crate::text::Ellipsis;
use crate::utils::{padding, slice_by_column, truncate_to_width, visible_width};

fn truncate(text: &str, width: usize) -> String {
    truncate_to_width(text, width, Ellipsis::Unicode, false)
}

fn split_at_clamped(s: &str, pos: usize) -> (&str, &str) {
    let mut p = pos.min(s.len());
    while !s.is_char_boundary(p) {
        p -= 1;
    }
    s.split_at(p)
}

impl Editor {
    pub(super) fn render_lines(&mut self, width: usize) -> Vec<String> {
        let right_gutter_width = self.right_gutter_width.min(width.saturating_sub(1));
        let render_width = width.saturating_sub(right_gutter_width).max(1);
        let padding_x = self.editor_padding_x();
        let border_visible = self.border_visible;
        let prompt_gutter = self.prompt_gutter_parts(render_width, padding_x);
        let content_area_width = self.content_width(render_width, padding_x);
        let input_prefix_width = self.input_prefix_width;
        let layout_width = self.layout_width(render_width, padding_x).saturating_sub(input_prefix_width).max(1);
        self.last_layout_width = layout_width;

        let (tl, tr, bl, br, hz, vt) = {
            let s = &self.theme.symbols;
            if self.border_style == EditorBorderStyle::Sharp {
                let b = &s.box_sharp;
                (b.top_left.clone(), b.top_right.clone(), b.bottom_left.clone(), b.bottom_right.clone(), b.horizontal.clone(), b.vertical.clone())
            } else {
                let b = &s.box_round;
                (b.top_left.clone(), b.top_right.clone(), b.bottom_left.clone(), b.bottom_right.clone(), b.horizontal.clone(), b.vertical.clone())
            }
        };
        let bc = self.border_color.clone();
        let border_width = self.horizontal_chrome_width(padding_x);
        let top_left = bc(&format!("{tl}{}", hz.repeat(padding_x)));
        let top_right = bc(&format!("{}{tr}", hz.repeat(padding_x)));
        let bottom_left = bc(&format!("{bl}{hz}{}", padding(padding_x.saturating_sub(1))));
        let horizontal = bc(&hz);

        let layout_lines = self.layout_text(layout_width);
        let visible_content_height = self.visible_content_height(layout_lines.len());
        self.update_scroll_offset(&layout_lines, visible_content_height);
        let visible_layout_lines: Vec<&LayoutLine> = layout_lines.iter().skip(self.scroll_offset).take(visible_content_height).collect();

        let mut result: Vec<String> = Vec::new();

        if border_visible {
            let top_fill_width = render_width.saturating_sub(border_width * 2);
            if let Some(top) = &self.top_border_content {
                if top.width <= top_fill_width {
                    let fill = top_fill_width - top.width;
                    result.push(format!("{top_left}{}{}{top_right}", top.content, bc(&hz.repeat(fill))));
                } else {
                    let truncated = truncate(&top.content, top_fill_width.saturating_sub(1));
                    let truncated_width = visible_width(&truncated);
                    let fill = top_fill_width.saturating_sub(truncated_width);
                    result.push(format!("{top_left}{truncated}{}{top_right}", bc(&hz.repeat(fill))));
                }
            } else {
                result.push(format!("{top_left}{}{top_right}", horizontal.repeat(top_fill_width)));
            }
        }

        let emit_cursor_marker = self.focused && self.autocomplete_state.is_none();
        let line_content_width = content_area_width.saturating_sub(input_prefix_width);
        let inline_hint = self.inline_hint().filter(|h| !h.is_empty());
        let hint_style: Rc<dyn Fn(&str) -> String> = self.theme.hint_style.clone().unwrap_or_else(|| Rc::new(|t: &str| format!("\x1b[2m{t}\x1b[0m")));
        let show_placeholder = self.is_editor_empty() && inline_hint.is_none() && self.placeholder.is_some();
        let placeholder = self.placeholder.clone().unwrap_or_default();
        let use_terminal_cursor = self.use_terminal_cursor;

        for (visible_index, layout_line) in visible_layout_lines.iter().enumerate() {
            let mut display_text = layout_line.text.clone();
            let mut display_width = layout_line.visible_width;
            let mut cursor_in_padding = false;
            let absolute_visible_index = self.scroll_offset + visible_index;
            let show_prompt_gutter = prompt_gutter.is_some() && visible_index == 0;
            let gutter_text = match &prompt_gutter {
                None => String::new(),
                Some((first, cont, _)) => if show_prompt_gutter { first.clone() } else { cont.clone() },
            };
            let input_prefix = if absolute_visible_index == 0 { self.input_prefix.clone().unwrap_or_default() } else { padding(input_prefix_width) };

            let mut has_cursor = layout_line.has_cursor && layout_line.cursor_pos.is_some();
            let marker = if emit_cursor_marker { CURSOR_MARKER } else { "" };

            if show_placeholder {
                let hint_text = hint_style(&truncate(&placeholder, line_content_width));
                // 플레이스홀더가 보여도 하드웨어 커서를 입력 시작에 닻 내린다(IME 조합 글이 프롬프트에 그려지게).
                let anchor_cursor = emit_cursor_marker && use_terminal_cursor && visible_index == 0;
                display_text = if anchor_cursor { format!("{marker}{hint_text}") } else { hint_text };
                display_width = visible_width(&placeholder).min(line_content_width);
                has_cursor = false;
            }

            if !border_visible && display_width > line_content_width {
                display_text = slice_by_column(&display_text, 0, line_content_width, true);
                display_width = visible_width(&display_text);
            }

            if !border_visible && line_content_width == 0 {
                if has_cursor && !use_terminal_cursor {
                    let zero_budget = visible_width(&gutter_text);
                    let replacement = match &self.cursor_override {
                        Some(o) if !o.is_empty() => (o.clone(), self.cursor_override_width.unwrap_or(1)),
                        _ => self.styled_input_cursor(),
                    };
                    if show_prompt_gutter && zero_budget > 0 {
                        // 틀이 한 줄을 다 먹어도 프롬프트 글리프는 남긴다.
                        let prompt_glyph = graphemes_str(&gutter_text).next().unwrap_or("").to_string();
                        let prompt_glyph_width = visible_width(&prompt_glyph);
                        let remaining = zero_budget.saturating_sub(prompt_glyph_width);
                        if remaining == 0 {
                            result.push(format!("\x1b[7m{prompt_glyph}\x1b[0m{marker}"));
                        } else {
                            let (t, _) = self.render_end_of_line_cursor_at_width_limit("", marker, remaining, Some(replacement));
                            result.push(format!("{prompt_glyph}{t}"));
                        }
                    } else {
                        let (t, _) = self.render_end_of_line_cursor_at_width_limit(&gutter_text, marker, zero_budget, Some(replacement));
                        result.push(t);
                    }
                } else if has_cursor && use_terminal_cursor {
                    result.push(Self::render_terminal_cursor_marker(&gutter_text, marker, visible_width(&gutter_text)));
                } else {
                    result.push(format!("{gutter_text}{}", if has_cursor { marker } else { "" }));
                }
                continue;
            }

            let ghost_text: Option<String> = if show_placeholder { Some(placeholder.clone()).filter(|p| !p.is_empty()) } else { inline_hint.clone() };

            if has_cursor && use_terminal_cursor {
                if !marker.is_empty() {
                    let (before, after) = split_at_clamped(&display_text, layout_line.cursor_pos.unwrap_or(0));
                    if after.is_empty() && ghost_text.is_some() {
                        let ghost = ghost_text.as_deref().unwrap_or("");
                        let room = line_content_width.saturating_sub(display_width);
                        let hint_text = hint_style(&truncate(ghost, room));
                        let new_text = format!("{before}{marker}{hint_text}");
                        display_width += visible_width(ghost).min(room);
                        display_text = new_text;
                    } else if after.is_empty() && !border_visible && display_width >= line_content_width {
                        display_text = Self::render_terminal_cursor_marker(before, marker, line_content_width);
                    } else {
                        display_text = format!("{before}{marker}{after}");
                    }
                }
            } else if has_cursor && !use_terminal_cursor {
                let (before, after) = split_at_clamped(&display_text, layout_line.cursor_pos.unwrap_or(0));
                let (before, after) = (before.to_string(), after.to_string());
                if !after.is_empty() {
                    // 커서가 글자 위에 있으면 그 자소를 반전해 그린다(폭은 그대로).
                    let first = graphemes_str(&after).next().unwrap_or("");
                    let rest_after = &after[first.len()..];
                    display_text = format!("{before}{marker}\x1b[7m{first}\x1b[0m{rest_after}");
                } else if let Some(over) = self.cursor_override.clone().filter(|o| !o.is_empty()) {
                    let override_width = self.cursor_override_width.unwrap_or(1);
                    if !border_visible && display_width + override_width > line_content_width {
                        let (t, w) = self.render_end_of_line_cursor_at_width_limit(&before, marker, line_content_width, Some((over, override_width)));
                        display_text = t;
                        display_width = w;
                    } else if let Some(ghost) = &ghost_text {
                        let avail = line_content_width.saturating_sub(display_width).saturating_sub(override_width);
                        let hint_text = hint_style(&truncate(ghost, avail));
                        display_text = format!("{before}{marker}{over}{hint_text}");
                        display_width += override_width + visible_width(ghost).min(avail);
                    } else {
                        display_text = format!("{before}{marker}{over}");
                        display_width += override_width;
                    }
                } else {
                    let (cursor, cursor_width) = self.styled_input_cursor();
                    if !border_visible && display_width + cursor_width > line_content_width {
                        let (t, w) = self.render_end_of_line_cursor_at_width_limit(&before, marker, line_content_width, None);
                        display_text = t;
                        display_width = w;
                    } else if let Some(ghost) = &ghost_text {
                        let avail = line_content_width.saturating_sub(display_width).saturating_sub(cursor_width);
                        let hint_text = hint_style(&truncate(ghost, avail));
                        display_text = format!("{before}{marker}{cursor}{hint_text}");
                        display_width += cursor_width + visible_width(ghost).min(avail);
                    } else {
                        display_text = format!("{before}{marker}{cursor}");
                        display_width += cursor_width;
                    }
                    if display_width > line_content_width && padding_x > 0 {
                        cursor_in_padding = true;
                    }
                }
            }

            let display_with_prefix = format!("{input_prefix}{display_text}");
            let line_pad = padding(line_content_width.saturating_sub(display_width));

            if !border_visible {
                result.push(format!("{gutter_text}{display_with_prefix}{line_pad}"));
                continue;
            }

            let is_last_line = visible_index == visible_layout_lines.len() - 1;
            let right_padding_width = padding_x.saturating_sub(usize::from(cursor_in_padding));
            if self.closed_border_box {
                let left_border = bc(&format!("{vt}{}", padding(padding_x)));
                let right_border = bc(&format!("{}{vt}", padding(right_padding_width)));
                result.push(format!("{left_border}{display_with_prefix}{line_pad}{right_border}"));
            } else if is_last_line {
                let bottom_right_padding = padding_x.saturating_sub(1).saturating_sub(usize::from(cursor_in_padding));
                let bottom_right_adjusted = bc(&format!("{}{hz}{br}", padding(bottom_right_padding)));
                result.push(format!("{bottom_left}{display_with_prefix}{line_pad}{bottom_right_adjusted}"));
            } else {
                let left_border = bc(&format!("{vt}{}", padding(padding_x)));
                let right_border = bc(&format!("{}{vt}", padding(right_padding_width)));
                result.push(format!("{left_border}{display_with_prefix}{line_pad}{right_border}"));
            }
        }

        if border_visible && self.closed_border_box {
            let bottom_fill_width = render_width.saturating_sub(border_width * 2);
            let bottom_left_closed = bc(&format!("{bl}{}", hz.repeat(padding_x)));
            let bottom_right_closed = bc(&format!("{}{br}", hz.repeat(padding_x)));
            result.push(format!("{bottom_left_closed}{}{bottom_right_closed}", horizontal.repeat(bottom_fill_width)));
        }

        if self.autocomplete_state.is_some()
            && let Some(list) = self.autocomplete_list.as_mut()
        {
            result.extend(list.render(render_width));
        }

        if right_gutter_width > 0 {
            let rg = padding(right_gutter_width);
            return result.into_iter().map(|l| format!("{l}{rg}")).collect();
        }
        result
    }
}

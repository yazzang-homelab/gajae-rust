//! 메모리 위의 글을 read 결과로 만든다. 원본 `#buildInMemoryTextResult`·`#buildInMemoryMultiRangeResult`(`read.ts:1596-1990`).
//! 아카이브 항목, 변환된 문서, 노트북, URL 본문이 같은 길을 쓴다. `read.rs`의 비공개 도우미를 `super::`로 쓴다.

use serde_json::{Map, Value, json};

use super::{
    DEFAULT_LIMIT, DisplayMode, MAX_COLUMNS, RANGE_LEADING_CONTEXT_LINES, RANGE_TRAILING_CONTEXT_LINES, RECEIPT_BYTES, RECEIPT_LINES, ToolResult, display_content, format_directional_footer,
    format_oversized_line_warning, format_receipt_footer, format_text_with_mode, range_bound, render_read_window, render_window_with,
};
use crate::meta::{Direction as MetaDirection, ResultBuilder, TruncationOptions, WindowOptions};
use crate::path::LineRange;
use crate::trunc::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, ReadWindow, WindowKind, select_read_window, truncate_head, truncate_head_bytes_raw};
use crate::truncate::Direction;

/// 결과의 출처 표지.
#[derive(Clone)]
pub(super) enum Source {
    None,
    Path(String),
    Url(String),
    Internal(String),
}

pub(super) struct MemOpts<'a> {
    pub details: Map<String, Value>,
    pub source: Source,
    pub entity_label: &'a str,
    pub raw: bool,
    pub immutable: bool,
    pub wrap_untrusted: bool,
    pub direction: Direction,
    /// 머리에 보존할 URL 머리글(UTF-16 단위 길이).
    pub protected_prefix_chars: Option<usize>,
    pub metadata_body_relative: bool,
    pub receipt_path: Option<&'a str>,
    pub body_footer_path: Option<&'a str>,
    pub spill_eligible: bool,
    pub result_byte_ceiling: Option<usize>,
}

impl<'a> MemOpts<'a> {
    pub fn new(entity_label: &'a str) -> Self {
        Self {
            details: Map::new(),
            source: Source::None,
            entity_label,
            raw: false,
            immutable: false,
            wrap_untrusted: false,
            direction: Direction::Head,
            protected_prefix_chars: None,
            metadata_body_relative: false,
            receipt_path: None,
            body_footer_path: None,
            spill_eligible: false,
            result_byte_ceiling: None,
        }
    }
}

/// 원본 `resolveFileDisplayMode(session, { raw, immutable })`의 (hash, 줄 번호).
pub(super) fn mode_for(display: DisplayMode, raw: bool, immutable: bool) -> (bool, bool) {
    if raw {
        return (false, false);
    }
    if immutable {
        return (false, display.immutable_numbers);
    }
    (display.hash_lines, !display.hash_lines && display.line_numbers)
}

fn builder(details: Map<String, Value>, source: &Source) -> ResultBuilder {
    let b = ResultBuilder::new(details);
    match source {
        Source::None => b,
        Source::Path(p) => b.source_path(p.clone()),
        Source::Url(u) => b.source_url(u.clone()),
        Source::Internal(u) => b.source_internal(u.clone()),
    }
}

/// JS `String.slice(0, n)`(UTF-16 단위).
pub(super) fn utf16_prefix(text: &str, n: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

fn wrap(text: String) -> String {
    crate::prompt_text::wrap_untrusted_content(&text)
}

/// 원본 `#buildInMemoryTextResult`.
pub(super) fn build_text(text: &str, offset: Option<usize>, limit: Option<usize>, o: MemOpts<'_>, display: DisplayMode) -> ToolResult {
    let (hash_eff, ln_eff) = mode_for(display, o.raw, o.immutable);
    let mut details = o.details;
    let all_lines: Vec<&str> = text.split('\n').collect();
    let total_lines = all_lines.len();
    let requested_start = offset.map_or(0, |v| v.saturating_sub(1));
    let requested_end = limit.map_or(total_lines, |l| (requested_start.saturating_add(l)).min(total_lines));
    let start_line = if offset.is_some_and(|v| v > 1) { requested_start.saturating_sub(RANGE_LEADING_CONTEXT_LINES) } else { requested_start };
    let end_line = if limit.is_some() { total_lines.min(requested_end + RANGE_TRAILING_CONTEXT_LINES) } else { requested_end };
    let start_line_display = start_line + 1;

    if requested_start >= total_lines {
        let suggestion = if total_lines == 0 { format!("The {} is empty.", o.entity_label) } else { format!("Use :1 to read from the start, or :{total_lines} to read the last line.") };
        let message = format!("Line {} is beyond end of {} ({total_lines} lines total). {suggestion}", requested_start + 1, o.entity_label);
        return builder(details, &o.source).text(message).done();
    }

    let direction = o.direction;
    let receipt = o.receipt_path.is_some();
    let body_footer_path = o.receipt_path.or(o.body_footer_path);
    let preserve_prefix = direction != Direction::Head && o.protected_prefix_chars.is_some_and(|n| n > 0);
    let protected_prefix = if preserve_prefix { utf16_prefix(text, o.protected_prefix_chars.unwrap_or(0)) } else { String::new() };
    let protected_prefix_lines = if preserve_prefix { protected_prefix.split('\n').count() - 1 } else { 0 };
    let range_start = if preserve_prefix { start_line.max(protected_prefix_lines) } else { start_line };

    let range_lines: Vec<&str> = if range_start < end_line { all_lines[range_start..end_line].to_vec() } else { Vec::new() };
    let range_text = range_lines.join("\n");
    let budget_lines = if receipt {
        RECEIPT_LINES
    } else if o.result_byte_ceiling.is_none() {
        DEFAULT_MAX_LINES
    } else {
        usize::MAX
    };
    let budget_bytes = if receipt { RECEIPT_BYTES } else { o.result_byte_ceiling.unwrap_or(DEFAULT_MAX_BYTES) };
    let relative_window = if receipt {
        select_read_window(text, &all_lines, direction, budget_lines, budget_bytes)
    } else {
        select_read_window(&range_text, &range_lines, direction, budget_lines, budget_bytes)
    };
    // 머리 방향 창이 첫 줄이 예산을 넘어 아무것도 못 그리면 옛 머리 절단기로 물러선다(원본 `oversizedHeadWindow`).
    let oversized_head = !receipt && direction == Direction::Head && o.result_byte_ceiling.is_none() && relative_window.kind == WindowKind::HeadOnly && relative_window.head.is_none();
    let legacy_ceiling = o.result_byte_ceiling.or(oversized_head.then_some(budget_bytes));
    let window = relative_window.rebased(if receipt { 0 } else { isize::try_from(range_start).unwrap_or(isize::MAX) });
    let body_relative = o.metadata_body_relative || (offset.is_some() && direction != Direction::Head);
    let mut metadata_window = if body_relative { relative_window.clone() } else { window.clone() };
    let hash = hash_eff;
    let numbers = ln_eff;
    let max_columns = if o.raw { 0 } else { MAX_COLUMNS };
    let body_raw = render_read_window(&window, false, false, max_columns);
    let body_rendered = render_read_window(&window, hash, numbers, max_columns);
    let raw_window = if preserve_prefix { format!("{protected_prefix}{body_raw}") } else { body_raw };
    let rendered_window = if preserve_prefix { format!("{protected_prefix}{body_rendered}") } else { body_rendered };
    let partial_tail = window.partial_tail().cloned();
    let partial_tail_warning = partial_tail.is_some() && hash && body_footer_path.is_some();
    if partial_tail_warning {
        metadata_window.output_lines_override = Some(0);
        metadata_window.output_bytes_override = Some(0);
    }
    let selected_content = window.segments().iter().map(|s| s.content.as_str()).collect::<Vec<_>>().join("\n");
    let shown_start = if preserve_prefix { 1 } else { window.head.as_ref().or(window.tail.as_ref()).map_or(start_line_display, |s| s.start_line) };
    details.insert("displayContent".into(), display_content(&raw_window, shown_start));

    let mut used_legacy = false;
    let mut output_text = match (&partial_tail, partial_tail_warning) {
        (Some(p), true) => format_oversized_line_warning(body_footer_path.unwrap_or_default(), p.start_line, p.source_line_bytes.unwrap_or(p.bytes), budget_bytes, total_lines),
        _ => rendered_window,
    };
    let mut truncation_result = None;
    if window.kind != WindowKind::Full && (!receipt || direction != Direction::Head) {
        let mut result = metadata_window.to_result(&selected_content);
        if !receipt && direction == Direction::Head {
            result.truncated = Some(true);
        }
        if partial_tail_warning {
            result.output_lines = Some(0);
            result.output_bytes = Some(0);
            result.last_line_exceeds_limit = Some(true);
        }
        details.insert("truncation".into(), result.to_json());
        truncation_result = Some(result);
    }

    if !receipt
        && direction == Direction::Head
        && let Some(ceiling) = legacy_ceiling
    {
        let legacy = truncate_head(&range_text, usize::MAX, ceiling);
        used_legacy = legacy.is_truncated();
        if used_legacy {
            details.insert("truncation".into(), legacy.to_json());
        } else {
            details.remove("truncation");
        }
        if legacy.first_line_exceeds_limit == Some(true) {
            let first_line = all_lines.get(start_line).copied().unwrap_or("");
            let first_line_bytes = first_line.len();
            let (snippet, _) = truncate_head_bytes_raw(first_line.as_bytes(), ceiling);
            if hash {
                output_text = format!(
                    "[Line {start_line_display} is {}, exceeds {} limit. Hashline output requires full lines; cannot compute hashes for a truncated preview.]",
                    crate::truncate::format_bytes(first_line_bytes),
                    crate::truncate::format_bytes(ceiling)
                );
            } else {
                output_text = format_text_with_mode(&snippet, start_line_display, false, numbers);
            }
            if snippet.is_empty() {
                output_text = format!("[Line {start_line_display} is {}, exceeds {} limit. Unable to display a valid UTF-8 snippet.]", crate::truncate::format_bytes(first_line_bytes), crate::truncate::format_bytes(ceiling));
            }
            details.insert("displayContent".into(), display_content(&snippet, start_line_display));
        } else if used_legacy {
            output_text = format_text_with_mode(&legacy.content, start_line_display, hash, numbers);
        } else {
            output_text = format_text_with_mode(&range_text, start_line_display, hash, numbers);
        }
        truncation_result = Some(legacy);
    }

    let user_limited_lines = limit.map(|_| end_line - start_line);
    let mut body_footer = None;
    if let Some(path) = body_footer_path
        && window.kind != WindowKind::Full
        && !partial_tail_warning
    {
        let footer = if direction == Direction::Head {
            if receipt {
                let shown_bytes: usize = metadata_window.segments().iter().map(|s| s.bytes).sum();
                Some(format_receipt_footer(path, metadata_window.head.as_ref().map_or(0, |h| h.lines), metadata_window.total_lines, shown_bytes))
            } else {
                None
            }
        } else {
            Some(format_directional_footer(path, &metadata_window))
        };
        if let Some(footer) = footer {
            output_text.push_str(&format!("\n\n{footer}"));
            if direction != Direction::Head {
                body_footer = Some(footer);
            }
        }
    } else if !receipt
        && window.kind == WindowKind::Full
        && let Some(user_limited) = user_limited_lines
        && start_line + user_limited < total_lines
    {
        let remaining = total_lines - (start_line + user_limited);
        let next_offset = start_line + user_limited + 1;
        output_text.push_str(&format!("\n\n[{remaining} more lines in {}. Use :{next_offset} to continue]", o.entity_label));
    }

    details.insert("spillEligible".into(), json!(o.spill_eligible && !selected_content.is_empty() && !window.has_partial_segment()));
    let text_out = if o.wrap_untrusted { wrap(output_text) } else { output_text };
    let mut b = builder(details, &o.source).text(text_out).body_truncation_footer(body_footer);
    if window.kind != WindowKind::Full && (!receipt || direction != Direction::Head) {
        if used_legacy && truncation_result.as_ref().is_some_and(|t| t.is_truncated()) {
            if let Some(t) = &truncation_result {
                b = b.truncation(t, MetaDirection::Head, &TruncationOptions { start_line: Some(start_line_display), total_file_lines: Some(total_lines), ..Default::default() });
            }
        } else {
            b = b.truncation_windows(
                &metadata_window,
                &WindowOptions {
                    notice_owner_body: body_footer_path.is_some() && direction != Direction::Head,
                    max_bytes: (direction != Direction::Head).then_some(budget_bytes),
                    range_base_window: body_relative,
                    ..Default::default()
                },
            );
        }
    } else if let Some(t) = &truncation_result
        && t.is_truncated()
    {
        b = b.truncation(t, MetaDirection::Head, &TruncationOptions { start_line: Some(start_line_display), total_file_lines: Some(total_lines), ..Default::default() });
    }
    b.done()
}

/// 원본 `#buildInMemoryMultiRangeResult`.
pub(super) fn build_multi(text: &str, ranges: &[LineRange], o: MemOpts<'_>, display: DisplayMode) -> ToolResult {
    let (hash, numbers) = mode_for(display, o.raw, o.immutable);
    let mut details = o.details;
    let all_lines: Vec<&str> = text.split('\n').collect();
    let total_lines = all_lines.len();
    let mut column_truncated = false;
    let direction = o.direction;
    let mut parts: Vec<String> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let mut has_partial = false;
    let source_label = match &o.source {
        Source::Path(p) | Source::Url(p) | Source::Internal(p) => p.clone(),
        Source::None => o.entity_label.to_string(),
    };
    let max_columns = if o.raw { 0 } else { MAX_COLUMNS };
    for range in ranges {
        if range.start > total_lines {
            notices.push(format!("[Range {} is beyond end of {} ({total_lines} lines total); skipped]", range_bound(range), o.entity_label));
            continue;
        }
        let effective_end = range.end.unwrap_or(total_lines).min(total_lines);
        let block_lines: Vec<&str> = all_lines[range.start - 1..effective_end].to_vec();
        let block_text = block_lines.join("\n");
        let requested_length = range.end.map_or(DEFAULT_LIMIT, |end| end + 1 - range.start);
        let block_max_lines = requested_length.min(DEFAULT_MAX_LINES);
        let block_max_bytes = DEFAULT_MAX_BYTES.max(block_max_lines * 512);
        let relative = select_read_window(&block_text, &block_lines, direction, block_max_lines, block_max_bytes);
        let window: ReadWindow = relative.rebased(isize::try_from(range.start - 1).unwrap_or(isize::MAX));
        has_partial |= window.has_partial_segment();
        let mut block_output = render_window_with(&window, hash, numbers, max_columns, false, &mut column_truncated);
        if let Some(partial) = window.partial_tail() {
            block_output = if hash {
                format_oversized_line_warning(&source_label, partial.start_line, partial.source_line_bytes.unwrap_or(partial.bytes), block_max_bytes, total_lines)
            } else {
                format!("{block_output}\n\n{}", format_directional_footer(&source_label, &window))
            };
        }
        parts.push(block_output);
    }
    let output_text = parts.join("\n\n…\n\n");
    let final_text = if notices.is_empty() {
        output_text
    } else if output_text.is_empty() {
        notices.join("\n")
    } else {
        format!("{output_text}\n{}", notices.join("\n"))
    };
    details.insert("spillEligible".into(), json!(!parts.is_empty() && !has_partial));
    let text_out = if o.wrap_untrusted { wrap(final_text) } else { final_text };
    builder(details, &o.source).text(text_out).column_truncated(if column_truncated { MAX_COLUMNS } else { 0 }).done()
}

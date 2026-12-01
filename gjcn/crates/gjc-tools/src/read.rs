//! read 도구: 로컬 파일·디렉터리·이미지 읽기. 원본 `tools/read.ts`의 로컬 경로 부분을 옮겼다.
//!
//! - 선택자: `:50`, `:50-`, `:50-200`, `:50+150`, 다중 범위(`:5-16,960-973`), `:raw`, 범위와 `raw`의 합성.
//! - 선택자 없는 읽기는 줄·바이트 예산(50줄/10 KiB) 안의 영수증(receipt)을 돌려주고, 방향(`truncation`)은 기본이 `last`다.
//! - 범위 읽기는 앞 1줄·뒤 3줄의 문맥을 더하고, 기본 방향은 `head`다.
//! - 결과의 `details`에는 원본과 같은 키(`resolvedPath`, `displayContent`, `truncation`, `spillEligible`, `isDirectory`)와
//!   `meta`(출처·절단 정보)가 들어간다. `[Showing lines …]` 같은 머리 방향 안내는 여기서 붙이지 않고
//!   마무리 단계([`crate::meta`])가 `meta`에서 만들어 붙인다.
//!
//! 원본은 파일을 8 KiB씩 흘려 읽으며 창을 고른다(`streamLinesFromFile`). 여기서는 파일 전체를 메모리에 읽은 뒤
//! 같은 상태 기계를 줄 단위로 돌린다. 고르는 줄과 통계는 같고, 메모리 사용량만 다르다.
//!
//! # 원본과 다른 점
//! - 원본 `raw` + 범위(`:raw:5-6`)는 범위의 끝을 쓰지 않고 시작 줄(문맥 1줄 포함)부터 파일 끝까지 읽는다. 그대로 따른다.
//!
//! # 미구현
//! - 코드 파일의 구조 요약(`read.summarize.enabled`, 원본 기본값 켜짐): 선택자 없이 읽은 코드 파일에서 본문을 접어 보여 주는 기능.
//!   여기서는 요약 없이 영수증 창을 돌려준다.
//! - 없는 경로의 접미 일치 해석(`suffixResolution`), 읽은 줄 캐시(`FileReadCache`), 충돌 마커 경고와 `:conflicts`.
//! - 문서 변환, 노트북, SQLite·아카이브·URL·내부 URI, ACP 편집기 버퍼 읽기.
//! - 설정 해석: `read.receiptBudgetLines/Bytes`, `read.defaultLimit`, `read.truncation`, `tools.outputMaxColumns`,
//!   `tools.readArtifactSpillThreshold`는 원본 기본값으로 고정이다.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::future::BoxFuture;
use gjc_core::dirtree::{MAX_ENTRIES, TreeEntry, TreeLimits, assemble, is_excluded};
use gjc_core::{AgentTool, ImageContent, SessionScope, ToolContext, ToolError, ToolResult, UserContentBlock};
use serde_json::{Map, Value, json};

use crate::edit_mode::ReadSummarySettings;
use crate::hashline::{format_hash_line, js_trim, js_trim_end};
use crate::meta::{Direction as MetaDirection, ResultBuilder, TruncationOptions, WindowOptions};
use crate::path::{LineRange, expand_path, parse_range_token, resolve_path, split_path_and_sel};
use crate::trunc::{
    By, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, ReadWindow, Segment, TruncationResult, WindowKind, format_middle_elision_marker, select_read_window, truncate_head_bytes_raw, truncate_tail_bytes,
    truncate_text_columns,
};
use crate::truncate::{Direction, format_bytes};
use crate::{join_err, req_str};

#[path = "read_archive.rs"]
mod read_archive;
#[path = "read_archive_exec.rs"]
mod read_archive_exec;
#[path = "read_archive_zip.rs"]
mod read_archive_zip;
#[path = "read_doc_exec.rs"]
mod read_doc_exec;
#[path = "read_doc.rs"]
mod read_doc;
#[path = "read_html.rs"]
mod read_html;
#[path = "read_html_md.rs"]
mod read_html_md;
#[path = "read_html_rules.rs"]
mod read_html_rules;
#[path = "read_mem.rs"]
mod read_mem;
#[path = "read_rule.rs"]
mod read_rule;
#[path = "read_url.rs"]
mod read_url;
#[path = "read_url_guard.rs"]
mod read_url_guard;
#[path = "read_resolve.rs"]
mod read_resolve;
#[path = "read_sqlite.rs"]
mod read_sqlite;
#[path = "read_sqlite_db.rs"]
mod read_sqlite_db;
#[path = "read_sqlite_exec.rs"]
mod read_sqlite_exec;

const DESCRIPTION: &str = include_str!("../prompts/read.md");

/// 선택자 없는 읽기(receipt)의 줄·바이트 예산. 원본 `read.receiptBudgetLines/Bytes` 기본값.
const RECEIPT_LINES: usize = 50;
const RECEIPT_BYTES: usize = 10 * 1024;
/// 원본 `read.defaultLimit` 기본값.
const DEFAULT_LIMIT: usize = 300;
const RANGE_LEADING_CONTEXT_LINES: usize = 1;
const RANGE_TRAILING_CONTEXT_LINES: usize = 3;
/// 원본 `RAW_COLLECTOR_MAX_BYTES`(= MAX_SUMMARY_BYTES, 2 MiB).
const RAW_COLLECTOR_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 원본 `tools.readArtifactSpillThreshold` 기본값(KiB 단위 256).
const READ_SPILL_THRESHOLD_BYTES: usize = 256 * 1024;
/// 원본 `MAX_IMAGE_INPUT_BYTES`.
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// 원본 `tools.outputMaxColumns` 기본값.
const MAX_COLUMNS: usize = 768;
const DIR_MAX_DEPTH: usize = 2;
const DIR_CHILD_LIMIT: usize = 12;
const DOC_EXTENSIONS: [&str; 9] = ["pdf", "doc", "docx", "ppt", "pptx", "xls", "xlsx", "rtf", "epub"];

/// `read` 도구.
#[derive(Debug, Clone)]
pub struct ReadTool {
    /// 세션의 edit 모드 상태. 있으면 표시 모드(앵커·줄 번호)와 설명이 현재 모델의 edit 모드를 따르고, 아래 두 필드는 쓰지 않는다.
    pub ctx: Option<std::sync::Arc<crate::edit_mode::EditModeContext>>,
    /// true면 `{N}|{line}` 줄 번호 접두를 붙인다(원본 `readLineNumbers`, 기본 false). hashline이 켜져 있으면 무시된다.
    pub line_numbers: bool,
    /// true면 `{N}{해시}|{line}` hashline 앵커 접두를 붙인다(원본 기본 편집 모드가 hashline이므로 기본 true). `:raw`에서는 꺼진다.
    pub hash_lines: bool,
}

impl Default for ReadTool {
    fn default() -> Self {
        Self { ctx: None, line_numbers: false, hash_lines: true }
    }
}

/// 원본 `resolveFileDisplayMode`의 결과.
#[derive(Debug, Clone, Copy)]
struct DisplayMode {
    hash_lines: bool,
    line_numbers: bool,
    /// 구조 요약 설정(`read.summarize.*`).
    summary: ReadSummarySettings,
    /// `immutable` 출처(URL 등)의 줄 번호 표시 여부: 앵커 없이 `readLineNumbers`만 따른다.
    immutable_numbers: bool,
    /// `fetch.enabled`.
    fetch_enabled: bool,
    /// 읽은 이미지를 모델 크기로 줄인다(원본 설정 `images.autoResize`, 기본 true).
    auto_resize_images: bool,
}

// ─── 선택자 ──────────────────────────────────────────────────────────────

/// 원본 `ParsedSelector`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedSel {
    None,
    Raw,
    Conflicts,
    Lines { ranges: Vec<LineRange>, raw: bool },
}

impl ParsedSel {
    /// 원본 `isRawSelector`.
    fn is_raw(&self) -> bool {
        matches!(self, ParsedSel::Raw | ParsedSel::Lines { raw: true, .. })
    }

    /// 원본 `selToOffsetLimit`: 첫 범위의 `(시작 줄, 줄 수)`.
    fn offset_limit(&self) -> (Option<usize>, Option<usize>) {
        match self {
            ParsedSel::Lines { ranges, .. } => match ranges.first() {
                Some(first) => (Some(first.start), first.end.map(|end| end + 1 - first.start)),
                None => (None, None),
            },
            _ => (None, None),
        }
    }
}

/// 원본 `parseLineRanges`: 쉼표로 나눈 범위를 시작 줄 순으로 정렬하고 겹치거나 맞닿은 것을 합친다.
/// 범위 모양이 아닌 조각이 있으면 `None`.
fn parse_line_ranges(sel: &str) -> Result<Option<Vec<LineRange>>, ToolError> {
    let mut parsed: Vec<LineRange> = Vec::new();
    for chunk in sel.split(',') {
        match parse_range_token(chunk) {
            Some(Ok(range)) => parsed.push(range),
            Some(Err(message)) => return Err(ToolError::new(message)),
            None => return Ok(None),
        }
    }
    parsed.sort_by_key(|r| r.start);
    let mut merged: Vec<LineRange> = Vec::new();
    for current in parsed {
        let Some(last) = merged.last_mut() else {
            merged.push(current);
            continue;
        };
        // 끝이 열린 범위는 파일 끝까지이므로 뒤의 범위를 모두 삼킨다.
        let Some(last_end) = last.end else { continue };
        if current.start <= last_end + 1 {
            if current.end.is_none_or(|end| end > last_end) {
                last.end = current.end;
            }
            continue;
        }
        merged.push(current);
    }
    Ok((!merged.is_empty()).then_some(merged))
}

/// 원본 `parseSel`. 모르는 선택자는 `None`으로 떨어진다(경로 분리 단계가 이미 걸렀다).
fn parse_sel(sel: &str) -> Result<ParsedSel, ToolError> {
    if sel.is_empty() {
        return Ok(ParsedSel::None);
    }
    if sel.contains(':') {
        let chunks: Vec<&str> = sel.split(':').collect();
        if let [a, b] = chunks.as_slice() {
            let range_chunk = if a.eq_ignore_ascii_case("raw") {
                Some(*b)
            } else if b.eq_ignore_ascii_case("raw") {
                Some(*a)
            } else {
                None
            };
            if let Some(chunk) = range_chunk
                && let Some(ranges) = parse_line_ranges(chunk)?
            {
                return Ok(ParsedSel::Lines { ranges, raw: true });
            }
        }
        return Ok(ParsedSel::None);
    }
    if sel.eq_ignore_ascii_case("raw") {
        return Ok(ParsedSel::Raw);
    }
    if sel.eq_ignore_ascii_case("conflicts") {
        return Ok(ParsedSel::Conflicts);
    }
    Ok(match parse_line_ranges(sel)? {
        Some(ranges) => ParsedSel::Lines { ranges, raw: false },
        None => ParsedSel::None,
    })
}

// ─── 줄 모으기(원본 `streamLinesFromFile`) ───────────────────────────────

/// 원본 `collect` 인자.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Collect {
    Head,
    Tail,
    Both,
}

#[derive(Debug, Clone)]
struct Preview {
    text: String,
    bytes: usize,
}

/// 원본 `tailPartial`: 꼬리 예산보다 큰 한 줄의 끝부분.
#[derive(Debug, Clone)]
struct TailPartial {
    text: String,
    bytes: usize,
    source_index: usize,
    source_line_bytes: usize,
}

/// 원본 `streamLinesFromFile`의 결과에서 쓰이는 값.
#[derive(Debug, Default)]
struct StreamResult {
    lines: Vec<String>,
    total_file_lines: usize,
    collected_bytes: usize,
    stopped_by_byte_limit: bool,
    first_line_preview: Option<Preview>,
    first_line_byte_length: Option<usize>,
    window_bytes_total: usize,
    window_lines_total: usize,
    window_start_index: usize,
    tail_partial: Option<TailPartial>,
    max_bytes: usize,
    head_lines: Option<Vec<String>>,
    head_bytes: Option<usize>,
    head_start_index: Option<usize>,
    degenerate_tail_budget: bool,
    degenerate_head_budget: bool,
    head_stopped_by_bytes: bool,
    head_stopped_by_lines: bool,
    ring_budget_lines: usize,
    ring_evicted_for_bytes: bool,
    ring_evicted_for_lines: bool,
    tail_dropped_for_bytes: bool,
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 원본 `capturePartialPreview`: 남긴 끝부분에서 글자 중간으로 시작하는 바이트를 건너뛴다.
fn partial_preview(kept: &[u8]) -> Preview {
    let mut start = 0usize;
    while kept.get(start).is_some_and(|b| b & 0xc0 == 0x80) {
        start += 1;
    }
    let aligned = kept.get(start..).unwrap_or_default();
    Preview { text: lossy(aligned), bytes: aligned.len() }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OneSided {
    Head,
    Tail,
}

/// 원본 `pushSplit`이 다루는 상태: 머리 창(both일 때)과 꼬리 고리 버퍼.
struct SplitState {
    both: bool,
    one_sided: Option<OneSided>,
    head_budget_bytes: usize,
    head_budget_lines: usize,
    ring_budget_bytes: usize,
    ring_budget_lines: usize,
    head_lines: Vec<String>,
    head_bytes: usize,
    head_sealed: bool,
    head_stopped_by_bytes: bool,
    head_stopped_by_lines: bool,
    ring: VecDeque<(String, usize)>,
    ring_bytes: usize,
    ring_start_index: usize,
    ring_origin_pending: bool,
    ring_evicted_for_bytes: bool,
    ring_evicted_for_lines: bool,
    tail_dropped_for_bytes: bool,
    oversized_pending: Option<TailPartial>,
}

impl SplitState {
    fn push(&mut self, index: usize, text: String, bytes: usize, dropped: bool, preview_override: Option<Preview>) {
        if self.both && self.one_sided != Some(OneSided::Tail) && !self.head_sealed {
            if dropped || bytes > self.head_budget_bytes {
                self.head_sealed = true;
                self.head_stopped_by_bytes = true;
            } else {
                let separator = usize::from(!self.head_lines.is_empty());
                if self.head_lines.len() < self.head_budget_lines && self.head_bytes + separator + bytes <= self.head_budget_bytes {
                    self.head_lines.push(text.clone());
                    self.head_bytes += separator + bytes;
                } else {
                    self.head_sealed = true;
                    if self.head_lines.len() >= self.head_budget_lines {
                        self.head_stopped_by_lines = true;
                    } else {
                        self.head_stopped_by_bytes = true;
                    }
                }
            }
        }
        if self.both && self.one_sided == Some(OneSided::Head) {
            return;
        }

        if dropped || bytes > self.ring_budget_bytes {
            let preview = preview_override.unwrap_or_else(|| {
                let (text, bytes) = truncate_tail_bytes(&text, self.ring_budget_bytes);
                Preview { text, bytes }
            });
            self.oversized_pending = Some(TailPartial { text: preview.text, bytes: preview.bytes, source_index: index, source_line_bytes: bytes });
            self.ring.clear();
            self.ring_bytes = 0;
            self.ring_origin_pending = true;
            self.tail_dropped_for_bytes = true;
            return;
        }

        if self.ring_origin_pending {
            self.ring_start_index = index;
            self.ring_origin_pending = false;
        }
        self.ring.push_back((text, bytes));
        self.ring_bytes += usize::from(self.ring.len() > 1) + bytes;
        self.oversized_pending = None;

        while self.ring.len() > self.ring_budget_lines || (self.ring_bytes > self.ring_budget_bytes && self.ring.len() > 1) {
            if self.ring.len() > self.ring_budget_lines {
                self.ring_evicted_for_lines = true;
            }
            if self.ring_bytes > self.ring_budget_bytes {
                self.ring_evicted_for_bytes = true;
            }
            let separator = usize::from(self.ring.len() > 1);
            let evicted = self.ring.pop_front().map_or(0, |(_, b)| b);
            self.ring_bytes = self.ring_bytes.saturating_sub(evicted + separator);
            self.ring_start_index += 1;
        }
        if self.ring.is_empty() {
            self.ring_origin_pending = true;
        }
    }
}

/// 원본 `streamLinesFromFile`: `start_line`(0부터)에서 시작해 줄·바이트 예산 안에서 줄을 모은다.
///
/// - `Collect::Head`: 앞에서부터 모으다 예산이 차면 멈춘다(통계는 끝까지 센다).
/// - `Collect::Tail`: 구간 `[start_line, collect_end_exclusive)`의 끝쪽을 고리 버퍼에 남긴다.
/// - `Collect::Both`: 구간이 통째로 예산에 들어가면 그대로, 아니면 예산을 반씩 나눠 머리와 꼬리를 남긴다.
///
/// 원본의 `selectedLineLimit` 인자와 `selectedBytesTotal` 결과는 호출부가 쓰지 않아 옮기지 않았다.
fn stream_lines(bytes: &[u8], start_line: usize, max_lines_to_collect: usize, max_bytes: usize, collect: Collect, collect_end_exclusive: Option<usize>) -> StreamResult {
    let both = collect == Collect::Both;
    let head_budget_bytes = if both { max_bytes / 2 } else { 0 };
    let ring_budget_bytes = if both { max_bytes.saturating_sub(head_budget_bytes) } else { max_bytes };
    let head_budget_lines = if both { (max_lines_to_collect / 2).max(1) } else { 0 };
    let ring_budget_lines = if both { max_lines_to_collect.saturating_sub(head_budget_lines) } else { max_lines_to_collect };
    let degenerate_head_budget = both && (head_budget_bytes == 0 || head_budget_lines == 0);
    let degenerate_tail_budget = both && (ring_budget_bytes == 0 || ring_budget_lines == 0);
    let window_end_exclusive = collect_end_exclusive.unwrap_or(usize::MAX);

    // head 수집 상태
    let mut collected: Vec<String> = Vec::new();
    let mut collected_bytes = 0usize;
    let mut stopped_by_byte_limit = false;
    let mut done_collecting = false;
    let mut first_line_preview: Option<Preview> = None;
    let mut first_line_byte_length: Option<usize> = None;

    // tail/both 수집 상태
    let mut full_fit = both;
    let mut fit: Vec<(String, usize)> = Vec::new();
    let mut fit_bytes = 0usize;
    let mut fit_start_index: Option<usize> = None;
    let mut split = SplitState {
        both,
        one_sided: None,
        head_budget_bytes,
        head_budget_lines,
        ring_budget_bytes,
        ring_budget_lines,
        head_lines: Vec::new(),
        head_bytes: 0,
        head_sealed: false,
        head_stopped_by_bytes: false,
        head_stopped_by_lines: false,
        ring: VecDeque::new(),
        ring_bytes: 0,
        ring_start_index: 0,
        ring_origin_pending: true,
        ring_evicted_for_bytes: false,
        ring_evicted_for_lines: false,
        tail_dropped_for_bytes: false,
        oversized_pending: None,
    };

    let mut window_bytes_total = 0usize;
    let mut window_lines_total = 0usize;
    let mut line_index = 0usize;

    // 원본은 끝 개행 뒤의 빈 줄도, 빈 파일의 빈 줄도 한 줄로 끝맺는다. `split`의 결과와 같다.
    for line in bytes.split(|&b| b == b'\n') {
        let len = line.len();
        let in_window = line_index >= start_line && line_index < window_end_exclusive;
        if in_window {
            window_bytes_total += len + usize::from(window_lines_total > 0);
            window_lines_total += 1;
        }

        if collect == Collect::Head {
            if line_index >= start_line {
                // 원본 `maybeCapturePreview`: 아직 한 줄도 모으지 못한 동안 첫 줄의 앞부분(최대 `max_bytes`)을 잡아 둔다.
                if !done_collecting && collected.is_empty() && first_line_preview.is_none() && len > 0 && max_bytes > 0 {
                    let (text, bytes) = truncate_head_bytes_raw(line.get(..len.min(max_bytes)).unwrap_or(line), max_bytes);
                    first_line_preview = Some(Preview { text, bytes });
                }
                if !done_collecting {
                    let separator = usize::from(!collected.is_empty());
                    if collected.len() >= max_lines_to_collect {
                        done_collecting = true;
                    } else if collected.is_empty() && len > max_bytes {
                        stopped_by_byte_limit = true;
                        done_collecting = true;
                        first_line_byte_length.get_or_insert(len);
                    } else if !collected.is_empty() && collected_bytes + separator + len > max_bytes {
                        stopped_by_byte_limit = true;
                        done_collecting = true;
                    } else {
                        collected.push(lossy(line));
                        collected_bytes += separator + len;
                        first_line_byte_length.get_or_insert(len);
                        if collected_bytes > max_bytes {
                            stopped_by_byte_limit = true;
                            done_collecting = true;
                        } else if collected.len() >= max_lines_to_collect {
                            done_collecting = true;
                        }
                    }
                } else {
                    first_line_byte_length.get_or_insert(len);
                }
            }
        } else if in_window {
            // 원본 `trimCurrentLineBuffer`: 한 줄에서 남겨 두는 것은 끝쪽 예산만큼이다.
            let cap = if full_fit { max_bytes } else { ring_budget_bytes };
            let mut dropped = len > cap;
            let mut kept = if dropped { line.get(len - cap..).unwrap_or(line) } else { line };
            let line_text = lossy(kept);
            let still_fits = full_fit && !dropped && fit.len() < max_lines_to_collect && fit_bytes + usize::from(!fit.is_empty()) + len <= max_bytes;
            if still_fits {
                fit_start_index.get_or_insert(line_index);
                fit_bytes += usize::from(!fit.is_empty()) + len;
                fit.push((line_text, len));
            } else {
                if full_fit {
                    // 원본 `transitionToSplit`: 통째로 들어가지 않으면 지금까지의 줄을 머리·꼬리 창으로 다시 흘린다.
                    full_fit = false;
                    split.one_sided = if degenerate_head_budget {
                        Some(OneSided::Tail)
                    } else if degenerate_tail_budget {
                        Some(OneSided::Head)
                    } else {
                        None
                    };
                    let base = fit_start_index.take().unwrap_or(line_index);
                    for (i, (text, line_bytes)) in std::mem::take(&mut fit).into_iter().enumerate() {
                        split.push(base + i, text, line_bytes, false, None);
                    }
                    fit_bytes = 0;
                    if kept.len() > ring_budget_bytes {
                        kept = kept.get(kept.len() - ring_budget_bytes..).unwrap_or(kept);
                        dropped = true;
                    }
                }
                let preview = (dropped || len > ring_budget_bytes).then(|| partial_preview(kept));
                split.push(line_index, line_text, len, dropped, preview);
            }
        }
        line_index += 1;
    }

    let head_mode = collect == Collect::Head;
    let tail_partial = if head_mode { None } else { split.oversized_pending.take() };
    let window_end = collect_end_exclusive.unwrap_or(line_index).min(line_index);
    let window_start_index = if head_mode {
        start_line
    } else if !split.ring.is_empty() {
        split.ring_start_index
    } else if let Some(partial) = &tail_partial {
        partial.source_index
    } else {
        window_end
    };
    let (head_lines, head_bytes) = if !both {
        (None, None)
    } else if full_fit {
        (Some(fit.into_iter().map(|(text, _)| text).collect()), Some(fit_bytes))
    } else {
        (Some(std::mem::take(&mut split.head_lines)), Some(split.head_bytes))
    };
    StreamResult {
        lines: if head_mode { collected } else { split.ring.iter().map(|(text, _)| text.clone()).collect() },
        total_file_lines: line_index,
        collected_bytes: if head_mode { collected_bytes } else { split.ring_bytes },
        stopped_by_byte_limit: if head_mode { stopped_by_byte_limit } else { split.ring_evicted_for_bytes },
        first_line_preview,
        first_line_byte_length,
        window_bytes_total,
        window_lines_total,
        window_start_index,
        tail_partial,
        max_bytes,
        head_lines,
        head_bytes,
        head_start_index: both.then_some(start_line),
        degenerate_tail_budget,
        degenerate_head_budget,
        head_stopped_by_bytes: split.head_stopped_by_bytes,
        head_stopped_by_lines: split.head_stopped_by_lines,
        ring_budget_lines,
        ring_evicted_for_bytes: split.ring_evicted_for_bytes,
        ring_evicted_for_lines: split.ring_evicted_for_lines,
        tail_dropped_for_bytes: split.tail_dropped_for_bytes,
    }
}

fn lines_segment(lines: &[String], bytes: usize, source_start: usize) -> Option<Segment> {
    (!lines.is_empty()).then(|| Segment { source_line_bytes: None, content: lines.join("\n"), lines: lines.len(), bytes, start_line: source_start + 1, end_line: source_start + lines.len() })
}

fn joined_bytes(lines: &[String]) -> usize {
    lines.iter().map(String::len).sum::<usize>() + lines.len().saturating_sub(1)
}

/// 원본 `streamResultWindow`: 모은 줄에서 창(머리·꼬리 조각과 줄 좌표)을 만든다. `collect`는 `Tail`이나 `Both`다.
fn stream_result_window(result: &StreamResult, collect: Collect, start_line: usize, collect_end_exclusive: Option<usize>) -> ReadWindow {
    let window_end = collect_end_exclusive.unwrap_or(result.total_file_lines).min(result.total_file_lines);
    let total_lines = result.window_lines_total;
    let total_bytes = result.window_bytes_total;
    let ring_lines = &result.lines;
    let partial = result.tail_partial.as_ref();
    let window = |kind: WindowKind, head: Option<Segment>, tail: Option<Segment>, elided_lines: usize, elided_bytes: usize, reason: Option<By>| ReadWindow {
        kind,
        head,
        tail,
        elided_lines,
        elided_bytes,
        total_lines,
        total_bytes,
        // 원본은 `full` 창에는 숨은 속성을 붙이지 않는다.
        max_bytes: (kind != WindowKind::Full).then_some(result.max_bytes),
        truncated_by: reason,
        output_lines_override: None,
        output_bytes_override: None,
    };
    let partial_segment = partial.map(|p| Segment {
        source_line_bytes: Some(p.source_line_bytes),
        content: p.text.clone(),
        lines: 1,
        bytes: p.bytes,
        start_line: p.source_index + 1,
        end_line: p.source_index + 1,
    });
    let tail = partial_segment.or_else(|| lines_segment(ring_lines, result.collected_bytes, result.window_start_index));
    let tail_start_index = partial.map_or(if ring_lines.is_empty() { window_end } else { result.window_start_index }, |p| p.source_index);
    let tail_count = if partial.is_some() { 1 } else { ring_lines.len() };
    let line_budget_won = partial.is_none() && result.ring_evicted_for_lines && tail_count >= result.ring_budget_lines;
    let tail_reason = if partial.is_some() || result.tail_dropped_for_bytes || (result.ring_evicted_for_bytes && !line_budget_won) {
        Some(By::Bytes)
    } else if line_budget_won || tail_count < total_lines {
        Some(By::Lines)
    } else {
        None
    };
    let untouched = partial.is_none() && !result.ring_evicted_for_bytes && !result.ring_evicted_for_lines && !result.tail_dropped_for_bytes;
    let tail_elided_bytes = total_bytes.saturating_sub(partial.map_or(result.collected_bytes, |p| p.bytes));
    let make_tail_only = |tail: Option<Segment>| window(WindowKind::TailOnly, None, tail, total_lines.saturating_sub(tail_count), tail_elided_bytes, tail_reason);

    if collect == Collect::Tail {
        if tail_count == total_lines && untouched {
            return window(WindowKind::Full, lines_segment(ring_lines, total_bytes, start_line), None, 0, 0, None);
        }
        return make_tail_only(tail);
    }

    let empty: Vec<String> = Vec::new();
    let head_lines = result.head_lines.as_ref().unwrap_or(&empty);
    let head_count = head_lines.len();
    let head_bytes = result.head_bytes.unwrap_or_else(|| joined_bytes(head_lines));
    let head = lines_segment(head_lines, head_bytes, result.head_start_index.unwrap_or(start_line));
    let head_end_exclusive = start_line + head_count;
    let head_reason = if result.degenerate_tail_budget {
        if result.head_stopped_by_bytes {
            Some(By::Bytes)
        } else if result.head_stopped_by_lines || head_count < total_lines {
            Some(By::Lines)
        } else {
            None
        }
    } else if result.ring_evicted_for_bytes || result.tail_dropped_for_bytes {
        Some(By::Bytes)
    } else if result.ring_evicted_for_lines || head_count < total_lines {
        Some(By::Lines)
    } else {
        None
    };
    let make_head_only = |head: Option<Segment>| window(WindowKind::HeadOnly, head, None, total_lines.saturating_sub(head_count), total_bytes.saturating_sub(head_bytes), head_reason);

    if head_count == total_lines && untouched {
        return window(WindowKind::Full, lines_segment(head_lines, total_bytes, start_line), None, 0, 0, None);
    }
    if result.degenerate_head_budget {
        return make_tail_only(tail);
    }
    if result.degenerate_tail_budget {
        return make_head_only(head);
    }
    if head_count == 0 {
        return make_tail_only(tail);
    }
    let Some(tail) = tail else { return make_head_only(head) };

    if tail_start_index <= head_end_exclusive {
        // 머리와 꼬리가 맞닿거나 겹친다. 겹친 줄은 꼬리 쪽에 둔다.
        let head_keep = tail_start_index.saturating_sub(start_line);
        if head_keep == 0 {
            return make_tail_only(Some(tail));
        }
        let kept_head_lines = head_lines.get(..head_keep).unwrap_or(head_lines);
        if partial.is_none() && head_keep + ring_lines.len() >= total_lines {
            let full_lines: Vec<String> = kept_head_lines.iter().chain(ring_lines.iter()).cloned().collect();
            return window(WindowKind::Full, lines_segment(&full_lines, total_bytes, start_line), None, 0, 0, None);
        }
        let Some(kept_head) = lines_segment(kept_head_lines, joined_bytes(kept_head_lines), start_line) else {
            return make_tail_only(Some(tail));
        };
        let (elided_lines, elided_bytes) = match partial {
            Some(p) => (tail_start_index.saturating_sub(start_line + head_keep), total_bytes.saturating_sub(kept_head.bytes + p.source_line_bytes)),
            None => (0, total_bytes.saturating_sub(kept_head.bytes + tail.bytes)),
        };
        return window(WindowKind::Middle, Some(kept_head), Some(tail), elided_lines, elided_bytes, Some(By::Middle));
    }

    let elided_lines = tail_start_index - head_end_exclusive;
    let partial_source_bytes = partial.map_or(tail.bytes, |p| p.source_line_bytes);
    window(WindowKind::Middle, head, Some(tail), elided_lines, total_bytes.saturating_sub(head_bytes + partial_source_bytes), Some(By::Middle))
}

// ─── 그리기 ──────────────────────────────────────────────────────────────

/// 원본 `formatTextWithMode`.
fn format_text_with_mode(text: &str, start_num: usize, hash_lines: bool, line_numbers: bool) -> String {
    if hash_lines {
        text.split('\n').enumerate().map(|(i, line)| format_hash_line(start_num + i, line)).collect::<Vec<_>>().join("\n")
    } else if line_numbers {
        text.split('\n').enumerate().map(|(i, line)| format!("{}|{line}", start_num + i)).collect::<Vec<_>>().join("\n")
    } else {
        text.to_string()
    }
}

/// 원본 `renderReadWindow`의 한 조각. 줄 일부만 남은 조각에는 앵커를 붙이지 않는다.
/// `number_partial`이 거짓이면 그런 조각에 줄 번호도 붙이지 않는다(다중 범위 쪽 규칙).
fn render_segment(segment: &Segment, hash_lines: bool, line_numbers: bool, max_columns: usize, number_partial: bool, column_truncated: &mut bool) -> String {
    let hash = hash_lines && !segment.is_partial();
    let numbers = !hash && line_numbers && (number_partial || !segment.is_partial());
    if !hash && max_columns > 0 {
        let (clipped, was_truncated) = truncate_text_columns(&segment.content, max_columns);
        *column_truncated |= was_truncated;
        return format_text_with_mode(&clipped, segment.start_line, false, numbers);
    }
    format_text_with_mode(&segment.content, segment.start_line, hash, numbers)
}

fn render_window_with(window: &ReadWindow, hash_lines: bool, line_numbers: bool, max_columns: usize, number_partial: bool, column_truncated: &mut bool) -> String {
    let mut render = |segment: &Segment| render_segment(segment, hash_lines, line_numbers, max_columns, number_partial, column_truncated);
    match window.kind {
        WindowKind::Full | WindowKind::HeadOnly => window.head.as_ref().map(&mut render).unwrap_or_default(),
        WindowKind::TailOnly => window.tail.as_ref().map(&mut render).unwrap_or_default(),
        WindowKind::Middle => match (&window.head, &window.tail) {
            (Some(head), Some(tail)) => {
                let head_text = render(head);
                let tail_text = render(tail);
                if window.elided_lines == 0 {
                    format!("{head_text}\n{tail_text}")
                } else {
                    format!("{head_text}\n{}\n{tail_text}", format_middle_elision_marker(window.elided_lines, window.elided_bytes))
                }
            }
            _ => String::new(),
        },
    }
}

/// 원본 `renderReadWindow`.
fn render_read_window(window: &ReadWindow, hash_lines: bool, line_numbers: bool, max_columns: usize) -> String {
    render_window_with(window, hash_lines, line_numbers, max_columns, true, &mut false)
}

fn kib(bytes: usize) -> usize {
    bytes.div_ceil(1024)
}

/// 원본 `formatDirectionalFooter`: 남긴 범위와 다시 읽는 방법을 본문 끝에 적는 안내.
fn format_directional_footer(read_path: &str, window: &ReadWindow) -> String {
    if window.kind == WindowKind::Full {
        return String::new();
    }
    let total = window.total_lines;
    let segments = window.segments();
    let shown_bytes = segments.iter().map(|s| s.bytes).sum::<usize>() + segments.len().saturating_sub(1);
    let reread = format!("re-read {read_path}:1-{total} or {read_path}:raw for the full file]");
    if let Some(partial) = window.partial_tail() {
        return format!(
            "[Showing last {} of line {} (line is {}); {reread}",
            format_bytes(partial.bytes),
            partial.start_line,
            format_bytes(partial.source_line_bytes.unwrap_or(partial.bytes))
        );
    }
    match (window.kind, &window.head, &window.tail) {
        (WindowKind::TailOnly, _, Some(tail)) => format!(
            "[Showing last {} of {total} lines (lines {}-{}, ~{} KiB); omitted lines 1-{}; {reread}",
            tail.lines,
            tail.start_line,
            tail.end_line,
            kib(shown_bytes),
            tail.start_line.saturating_sub(1)
        ),
        (WindowKind::Middle, Some(head), Some(tail)) => format!(
            "[Showing lines 1-{} and {}-{} of {total} (~{} KiB); omitted lines {}-{}; {reread}",
            head.end_line,
            tail.start_line,
            tail.end_line,
            kib(shown_bytes),
            head.end_line + 1,
            tail.start_line.saturating_sub(1)
        ),
        (_, head, _) => format!("[Showing first {} of {total} lines (~{} KiB); {reread}", head.as_ref().map_or(0, |h| h.lines), kib(shown_bytes)),
    }
}

/// 원본 `formatOversizedLineWarning`.
fn format_oversized_line_warning(read_path: &str, line_number: usize, line_bytes: usize, max_bytes: usize, full_file_lines: usize) -> String {
    format!(
        "[Line {line_number} is {}, exceeds {} limit. Hashline output requires full lines; cannot compute hashes for a truncated preview. Re-read {read_path}:1-{full_file_lines} or {read_path}:raw for the full file]",
        format_bytes(line_bytes),
        format_bytes(max_bytes)
    )
}

fn retained_part(direction: Direction, unit: &str) -> String {
    match direction {
        Direction::Head => String::new(),
        Direction::Last => format!("; retained last {unit}"),
        Direction::Both => format!("; retained first and last {unit}"),
    }
}

/// 원본 `formatRawReadCapNotice`.
fn format_raw_read_cap_notice(max_bytes: usize, file_size: usize, direction: Direction) -> String {
    format!("[Raw read capped at {} of {}{}; re-read a line range to narrow the view]", format_bytes(max_bytes), format_bytes(file_size), retained_part(direction, "bytes"))
}

/// 원본 `formatReceiptFooter`.
fn format_receipt_footer(read_path: &str, shown_lines: usize, total_lines: usize, shown_bytes: usize) -> String {
    format!("[Showing first {shown_lines} of {total_lines} lines (~{} KiB); re-read {read_path}:1-{total_lines} or {read_path}:raw for the full file]", kib(shown_bytes))
}

fn display_content(text: &str, start_line: usize) -> Value {
    json!({ "text": text, "startLine": start_line })
}

// ─── 로컬 텍스트 파일 ────────────────────────────────────────────────────

struct TextRead<'a> {
    bytes: &'a [u8],
    file_size: usize,
    /// 선택자를 뗀, 사용자가 준 경로(안내문에 그대로 쓴다).
    local_read_path: &'a str,
    absolute_path: &'a str,
    display: DisplayMode,
    explicit_direction: Option<Direction>,
}

/// 요약 쪽 상한(원본 `MAX_SUMMARY_BYTES`·`MAX_SUMMARY_LINES`).
const MAX_SUMMARY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUMMARY_LINES: usize = 20_000;
/// 원본 `PROSE_SUMMARY_EXTENSIONS`: `read.summarize.prose`가 꺼져 있으면 요약하지 않는 확장자.
const PROSE_SUMMARY_EXTENSIONS: [&str; 2] = [".md", ".txt"];

/// 원본 `countTextLines`.
fn count_text_lines(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.split('\n').count() }
}

/// 원본 `canMergeBracePair`: 접힌 구간 앞줄이 `{`/`(`/`[`로 끝나고 뒷줄이 짝 닫는 괄호(뒤에 `;,)]}`만 허용)로 시작하면 한 줄로 합친다.
fn can_merge_brace_pair(head_line: &str, tail_line: &str) -> bool {
    let head = js_trim_end(head_line);
    let tail = js_trim(tail_line);
    let closer = match head.chars().last() {
        Some('{') => '}',
        Some('(') => ')',
        Some('[') => ']',
        _ => return false,
    };
    match tail.strip_prefix(closer) {
        Some(rest) => rest.chars().all(|c| matches!(c, ';' | ',' | ')' | ']' | '}')),
        None => false,
    }
}

/// 요약을 그릴 때의 한 단위(원본 `Unit`).
enum SummaryUnit {
    Line { line: usize, text: String },
    Elided { start: usize, end: usize },
    Merged { start: usize, end: usize, head: String, tail: String },
}

/// 원본 `#renderSummary`의 결과.
struct RenderedSummary {
    text: String,
    display_text: String,
    elided_spans: usize,
    elided_lines: usize,
    capped: bool,
    omission_notice: String,
}

/// 원본 `formatSummaryElisionFooter`.
fn format_summary_elision_footer(read_path: &str, elided_spans: usize, elided_lines: usize) -> String {
    if elided_spans == 0 {
        return String::new();
    }
    let span_word = if elided_spans == 1 { "region" } else { "regions" };
    let line_word = if elided_lines == 1 { "line" } else { "lines" };
    let line_part = if elided_lines > 0 { format!("{elided_lines} {line_word} across ") } else { String::new() };
    format!("[{line_part}{elided_spans} elided {span_word}; read {read_path}:raw or a line range like {read_path}:1-9999 for verbatim content]")
}

/// 원본 `formatSummaryCapFooter`.
fn format_summary_cap_footer(read_path: &str, max_bytes: usize, total_lines: usize, direction: Direction) -> String {
    let direction_part = if direction == Direction::Head { String::new() } else { format!("; truncation: {}", match direction { Direction::Head => "head", Direction::Last => "last", Direction::Both => "both" }) };
    format!("[Summary truncated at {} KiB{direction_part}; re-read {read_path}:1-{total_lines} or {read_path}:raw for the full source]", kib(max_bytes))
}

/// 원본 `#renderSummary`(`read.ts:2501`): 조각을 줄 단위로 펴고, 남긴 머리줄·접힘·남긴 꼬리줄이 `… {` / `}` 모양이면 `.. ` 한 줄로 합친 뒤
/// 바이트 상한을 넘으면 연속한 가장자리 창만 남긴다.
fn render_summary(summary: &gjc_ast::summary::SummaryResult, direction: Direction, hash_lines: bool, line_numbers: bool, cap_bytes: usize) -> RenderedSummary {
    let line_numbers = if hash_lines { false } else { line_numbers };
    let mut raw: Vec<SummaryUnit> = Vec::new();
    for segment in &summary.segments {
        if segment.kind == "elided" {
            raw.push(SummaryUnit::Elided { start: segment.start_line as usize, end: segment.end_line as usize });
            continue;
        }
        let text = segment.text.as_deref().unwrap_or("");
        if text.is_empty() {
            continue;
        }
        for (i, line) in text.split('\n').enumerate() {
            raw.push(SummaryUnit::Line { line: segment.start_line as usize + i, text: line.to_string() });
        }
    }

    let mut units: Vec<SummaryUnit> = Vec::new();
    let mut iter = raw.into_iter().peekable();
    while let Some(cur) = iter.next() {
        if let SummaryUnit::Elided { .. } = cur {
            let mergeable = matches!((units.last(), iter.peek()), (Some(SummaryUnit::Line { text: prev, .. }), Some(SummaryUnit::Line { text: next, .. })) if can_merge_brace_pair(prev, next));
            if mergeable {
                let Some(SummaryUnit::Line { line: start, text: head }) = units.pop() else { unreachable!() };
                let Some(SummaryUnit::Line { line: end, text: tail }) = iter.next() else { unreachable!() };
                units.push(SummaryUnit::Merged { start, end, head, tail });
                continue;
            }
        }
        units.push(cur);
    }

    // (모델에 보이는 글, 화면 글, 암묵적으로 접힌 줄 수)
    let rendered: Vec<(String, String, usize)> = units
        .iter()
        .map(|unit| match unit {
            SummaryUnit::Elided { start, end } => ("...".to_string(), "...".to_string(), end - start + 1),
            SummaryUnit::Merged { start, end, head, tail } => {
                let merged = format!("{} .. {}", js_trim_end(head), js_trim(tail));
                let model = if hash_lines {
                    format!("{}-{}{}{merged}", crate::hashline::format_line_hash(*start, head), crate::hashline::format_line_hash(*end, tail), crate::hashline::HL_BODY_SEP)
                } else if line_numbers {
                    format!("{start}-{end}|{merged}")
                } else {
                    merged.clone()
                };
                (model, merged, end.saturating_sub(*start).saturating_sub(1))
            }
            SummaryUnit::Line { line, text } => {
                let model = if hash_lines {
                    format_hash_line(*line, text)
                } else if line_numbers {
                    format!("{line}|{text}")
                } else {
                    text.clone()
                };
                (model, text.clone(), 0)
            }
        })
        .collect();

    // 접두합은 각 단위의 구분자(개행)를 포함한다. 마지막 구분자를 빼면 본문의 UTF-8 크기가 된다.
    let mut bytes = vec![0usize];
    for (model, _, _) in &rendered {
        bytes.push(bytes[bytes.len() - 1] + model.len() + 1);
    }
    let unit_start = |u: &SummaryUnit| match u {
        SummaryUnit::Line { line, .. } => *line,
        SummaryUnit::Elided { start, .. } | SummaryUnit::Merged { start, .. } => *start,
    };
    let unit_end = |u: &SummaryUnit| match u {
        SummaryUnit::Line { line, .. } => *line,
        SummaryUnit::Elided { end, .. } | SummaryUnit::Merged { end, .. } => *end,
    };
    let omission_marker = |head: usize, tail: usize| format!("[\u{2026} source lines {}-{} omitted \u{2026}]", unit_start(&units[head]), unit_end(&units[tail - 1]));
    let count = units.len();
    let mut head = count;
    let mut tail = count;
    let cap_dropped = bytes[count] - 1 > cap_bytes;
    if cap_dropped {
        head = 0;
        let fits = |next_head: usize, next_tail: usize| bytes[next_head] + bytes[count] - bytes[next_tail] + omission_marker(next_head, next_tail).len() <= cap_bytes;
        let mut head_blocked = direction == Direction::Last;
        let mut tail_blocked = direction == Direction::Head;
        // 연속한 가장자리 창만 남긴다: 너무 큰 단위는 그쪽 가장자리를 막을 뿐, 앵커를 쪼개거나 흩어진 줄을 남기지 않는다.
        while head + 1 < tail && (!head_blocked || !tail_blocked) {
            let take_head = !head_blocked && (tail_blocked || bytes[head] <= bytes[count] - bytes[tail]);
            if take_head {
                if fits(head + 1, tail) { head += 1 } else { head_blocked = true }
            } else if fits(head, tail - 1) {
                tail -= 1;
            } else {
                tail_blocked = true;
            }
        }
    }
    let mut model_parts: Vec<String> = Vec::new();
    let mut display_parts: Vec<String> = Vec::new();
    let mut elided_spans = 0usize;
    let mut elided_lines = 0usize;
    let mut omission_notice = String::new();
    for (index, unit) in units.iter().enumerate() {
        if index >= head && index < tail {
            if index == head {
                let marker = omission_marker(head, tail);
                // 표식이 상한보다 크면 본문에 넣지 않고 복구 안내와 함께 둔다.
                if marker.len() > cap_bytes {
                    omission_notice = marker;
                } else {
                    model_parts.push(marker.clone());
                    display_parts.push(marker);
                }
            }
            elided_spans += 1;
            elided_lines += match unit {
                SummaryUnit::Line { .. } => 1,
                SummaryUnit::Elided { start, end } | SummaryUnit::Merged { start, end, .. } => end - start + 1,
            };
        } else {
            let (model, display, implicit) = &rendered[index];
            model_parts.push(model.clone());
            display_parts.push(display.clone());
            if !matches!(unit, SummaryUnit::Line { .. }) {
                elided_spans += 1;
            }
            elided_lines += implicit;
        }
    }
    RenderedSummary { text: model_parts.join("\n"), display_text: display_parts.join("\n"), elided_spans, elided_lines, capped: cap_dropped, omission_notice }
}

impl TextRead<'_> {
    /// 원본 `#trySummarize` + 요약 가지(`read.ts:2957-2998`): 선택자 없는 읽기에서 코드 파일을 구조 요약으로 낸다.
    /// 요약하지 않으면(`None`) 호출자가 일반 영수증 경로로 이어간다.
    fn try_summary(&self) -> Option<ToolResult> {
        let settings = self.display.summary;
        if !settings.enabled {
            return None;
        }
        let ext = Path::new(self.absolute_path).extension().and_then(|e| e.to_str()).map(|e| format!(".{}", e.to_ascii_lowercase())).unwrap_or_default();
        if !settings.prose && PROSE_SUMMARY_EXTENSIONS.contains(&ext.as_str()) {
            return None;
        }
        if self.file_size > MAX_SUMMARY_BYTES {
            return None;
        }
        let code = lossy(self.bytes);
        if count_text_lines(&code) > MAX_SUMMARY_LINES {
            return None;
        }
        let summary = gjc_ast::summary::summarize_code(gjc_ast::summary::SummaryOptions {
            code,
            path: Some(self.absolute_path.to_string()),
            min_body_lines: Some(settings.min_body_lines),
            min_comment_lines: Some(settings.min_comment_lines),
            ..Default::default()
        })
        .ok()?;
        if !(summary.parsed && summary.elided) {
            return None;
        }
        // 원본 `resolveEffectiveDirection(…, "local-summary")`: 명시 값이 없으면 `head`.
        let direction = self.explicit_direction.unwrap_or(Direction::Head);
        let hash_lines = self.display.hash_lines;
        let cap_bytes = (settings.max_kib * 1024.0).max(0.0) as usize;
        let rendered = render_summary(&summary, direction, hash_lines, self.display.line_numbers, cap_bytes);
        let footer = format_summary_elision_footer(self.local_read_path, rendered.elided_spans, rendered.elided_lines);
        let cap_footer = if rendered.capped { format_summary_cap_footer(self.local_read_path, cap_bytes, summary.total_lines as usize, direction) } else { String::new() };
        let model_text = [rendered.text.as_str(), rendered.omission_notice.as_str(), footer.as_str(), cap_footer.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
        let mut details = Map::new();
        details.insert("spillEligible".into(), json!(false));
        details.insert("displayContent".into(), display_content(&rendered.display_text, 1));
        details.insert("summary".into(), json!({ "lines": count_text_lines(&rendered.text), "elidedSpans": rendered.elided_spans, "elidedLines": rendered.elided_lines }));
        Some(ResultBuilder::new(details).text(model_text).source_path(self.absolute_path).done())
    }

    /// 원본 `execute`의 "Raw text or line-range mode" 가지(`read.ts:3026-3410`).
    fn single(&self, parsed: &ParsedSel) -> ToolResult {
        if *parsed == ParsedSel::None
            && let Some(result) = self.try_summary()
        {
            return result;
        }
        let (offset, limit) = parsed.offset_limit();
        let is_bare_receipt = *parsed == ParsedSel::None;
        let raw_selector = parsed.is_raw();
        // 원본 `resolveEffectiveDirection`: 선택자 없는 읽기만 `read.truncation`(기본 `last`)을 따르고 나머지는 `head`다.
        let direction = self.explicit_direction.unwrap_or(if is_bare_receipt { Direction::Last } else { Direction::Head });

        let requested_start = offset.map_or(0, |o| o.saturating_sub(1));
        let expand_start = offset.is_some_and(|o| o > 1);
        let leading_context = if expand_start { requested_start.min(RANGE_LEADING_CONTEXT_LINES) } else { 0 };
        let trailing_context = if limit.is_some() { RANGE_TRAILING_CONTEXT_LINES } else { 0 };
        let start_line = requested_start - leading_context;
        let start_line_display = start_line + 1;

        let effective_limit = if raw_selector { usize::MAX } else { limit.unwrap_or(DEFAULT_LIMIT) };
        let selected_span = effective_limit.saturating_add(leading_context + trailing_context);
        let max_lines_to_collect = if raw_selector {
            usize::MAX
        } else if is_bare_receipt {
            RECEIPT_LINES
        } else {
            selected_span.min(DEFAULT_MAX_LINES)
        };
        let max_bytes_for_read = if raw_selector {
            RAW_COLLECTOR_MAX_BYTES.max(READ_SPILL_THRESHOLD_BYTES)
        } else if is_bare_receipt {
            RECEIPT_BYTES
        } else {
            DEFAULT_MAX_BYTES.max(max_lines_to_collect * 512)
        };
        let collect = match direction {
            Direction::Head => Collect::Head,
            Direction::Last => Collect::Tail,
            Direction::Both => Collect::Both,
        };
        let collect_end_exclusive = if raw_selector || is_bare_receipt { None } else { Some(start_line.saturating_add(selected_span)) };

        let stream = stream_lines(self.bytes, start_line, max_lines_to_collect, max_bytes_for_read, collect, collect_end_exclusive);
        let total_file_lines = stream.total_file_lines;

        if requested_start >= total_file_lines {
            let suggestion =
                if total_file_lines == 0 { "The file is empty.".to_string() } else { format!("Use :1 to read from the start, or :{total_file_lines} to read the last line.") };
            let mut details = Map::new();
            details.insert("resolvedPath".into(), json!(self.absolute_path));
            return ResultBuilder::new(details).text(format!("Line {} is beyond end of file ({total_file_lines} lines total). {suggestion}", requested_start + 1)).done();
        }

        if collect != Collect::Head {
            return self.directional(&stream, collect, direction, start_line, collect_end_exclusive, is_bare_receipt, raw_selector, offset, limit, max_bytes_for_read);
        }

        // ── head 방향: 원본의 옛 수집기 그대로(`read.ts:3259-3408`) ──
        let should_add_hash_lines = !raw_selector && self.display.hash_lines;
        let should_add_line_numbers = !raw_selector && !should_add_hash_lines && self.display.line_numbers;
        let mut collected_lines = stream.lines;
        let mut column_truncated = 0usize;
        if !raw_selector && !should_add_hash_lines {
            let (clipped, was_truncated) = truncate_text_columns(&collected_lines.join("\n"), MAX_COLUMNS);
            if was_truncated {
                collected_lines = clipped.split('\n').map(str::to_string).collect();
                column_truncated = MAX_COLUMNS;
            }
        }
        let selected_content = collected_lines.join("\n");
        let collected_count = collected_lines.len();
        let collected_bytes = stream.collected_bytes;
        let total_selected_lines = total_file_lines - start_line;
        let was_truncated = collected_count < total_selected_lines || stream.stopped_by_byte_limit;
        let first_line_exceeds_limit = stream.first_line_byte_length.is_some_and(|n| n > max_bytes_for_read);
        let truncation = TruncationResult {
            content: selected_content.clone(),
            truncated: Some(was_truncated),
            truncated_by: if stream.stopped_by_byte_limit {
                Some(By::Bytes)
            } else if was_truncated {
                Some(By::Lines)
            } else {
                None
            },
            total_lines: total_selected_lines,
            total_bytes: collected_bytes,
            output_lines: Some(collected_count),
            output_bytes: Some(collected_bytes),
            last_line_partial: Some(false),
            first_line_exceeds_limit: Some(first_line_exceeds_limit),
            ..Default::default()
        };
        let spill_eligible = !is_bare_receipt && collected_count > 0;
        let format_text = |text: &str| format_text_with_mode(text, start_line_display, should_add_hash_lines, should_add_line_numbers);

        let mut details = Map::new();
        let mut shown: Option<String> = Some(selected_content.clone());
        let mut with_meta_truncation = false;
        let mut output_text;
        if first_line_exceeds_limit {
            let first_line_bytes = stream.first_line_byte_length.unwrap_or(0);
            let snippet = stream.first_line_preview.map_or(String::new(), |p| p.text);
            if should_add_hash_lines {
                output_text = format!(
                    "[Line {start_line_display} is {}, exceeds {} limit. Hashline output requires full lines; cannot compute hashes for a truncated preview.]",
                    format_bytes(first_line_bytes),
                    format_bytes(max_bytes_for_read)
                );
                shown = None;
            } else {
                output_text = format_text(&snippet);
                shown = Some(snippet.clone());
            }
            if snippet.is_empty() {
                output_text =
                    format!("[Line {start_line_display} is {}, exceeds {} limit. Unable to display a valid UTF-8 snippet.]", format_bytes(first_line_bytes), format_bytes(max_bytes_for_read));
            }
            details.insert("truncation".into(), truncation.to_json());
            with_meta_truncation = true;
        } else if was_truncated {
            output_text = format_text(&selected_content);
            details.insert("truncation".into(), truncation.to_json());
            with_meta_truncation = true;
        } else {
            output_text = format_text(&selected_content);
            if start_line + collected_count < total_file_lines {
                let remaining = total_file_lines - (start_line + collected_count);
                output_text.push_str(&format!("\n\n[{remaining} more lines in file. Use :{} to continue]", start_line + collected_count + 1));
            }
        }
        details.insert("spillEligible".into(), json!(spill_eligible));
        if is_bare_receipt && (was_truncated || collected_count < total_file_lines) {
            output_text.push_str(&format!("\n\n{}", format_receipt_footer(self.local_read_path, collected_count, total_file_lines, collected_bytes)));
        }
        if raw_selector && was_truncated {
            output_text.push_str(&format!("\n\n{}", format_raw_read_cap_notice(max_bytes_for_read, self.file_size, direction)));
        }
        if let Some(text) = shown {
            details.insert("displayContent".into(), display_content(&text, start_line_display));
        }

        let mut builder = ResultBuilder::new(details).text(output_text).source_path(self.absolute_path);
        if with_meta_truncation {
            // 머리 방향 영수증은 안내를 마무리 단계에 맡긴다. 거기서 `:N to continue`가 붙는다.
            builder = builder.truncation(
                &truncation,
                MetaDirection::Head,
                &TruncationOptions { start_line: Some(start_line_display), total_file_lines: Some(total_file_lines), ..Default::default() },
            );
        }
        builder.column_truncated(column_truncated).done()
    }

    /// 원본 `collectMode !== "head"` 가지(`read.ts:3125-3258`): 꼬리나 양끝을 남기는 창.
    #[allow(clippy::too_many_arguments)]
    fn directional(
        &self,
        stream: &StreamResult,
        collect: Collect,
        direction: Direction,
        start_line: usize,
        collect_end_exclusive: Option<usize>,
        is_bare_receipt: bool,
        raw_selector: bool,
        offset: Option<usize>,
        limit: Option<usize>,
        max_bytes_for_read: usize,
    ) -> ToolResult {
        let total_file_lines = stream.total_file_lines;
        let mut window = stream_result_window(stream, collect, start_line, collect_end_exclusive);
        // 절단 메타는 고른 구간 기준 좌표로 적는다. 본문은 파일 줄 번호를 쓴다.
        let mut metadata_window = window.rebased(-isize::try_from(start_line).unwrap_or(isize::MAX));
        let directional_partial = window.has_partial_segment();
        let should_add_hash_lines = !raw_selector && self.display.hash_lines;
        let should_add_line_numbers = !raw_selector && !should_add_hash_lines && self.display.line_numbers;
        let max_columns = if raw_selector { 0 } else { MAX_COLUMNS };
        let mut column_truncated = 0usize;
        if !raw_selector && !should_add_hash_lines && window.segments().iter().any(|s| truncate_text_columns(&s.content, max_columns).1) {
            column_truncated = max_columns;
        }
        let selected_content = window.segments().iter().map(|s| s.content.as_str()).collect::<Vec<_>>().join("\n");
        let partial_tail = window.partial_tail().cloned();
        let partial_tail_warning = partial_tail.is_some() && should_add_hash_lines;
        if partial_tail_warning {
            window.output_lines_override = Some(0);
            window.output_bytes_override = Some(0);
            metadata_window.output_lines_override = Some(0);
            metadata_window.output_bytes_override = Some(0);
        }
        let window_result = (window.kind != WindowKind::Full).then(|| {
            let mut result = metadata_window.to_result(&selected_content);
            if partial_tail_warning {
                result.output_lines = Some(0);
                result.output_bytes = Some(0);
                result.last_line_exceeds_limit = Some(true);
            }
            result
        });
        let raw_window = render_read_window(&window, false, false, max_columns);
        let mut output_text = match (&partial_tail, partial_tail_warning) {
            (Some(partial), true) => {
                format_oversized_line_warning(self.local_read_path, partial.start_line, partial.source_line_bytes.unwrap_or(partial.bytes), max_bytes_for_read, total_file_lines)
            }
            _ => render_read_window(&window, should_add_hash_lines, should_add_line_numbers, max_columns),
        };
        let window_end = collect_end_exclusive.unwrap_or(total_file_lines).min(total_file_lines);
        let mut body_footer: Option<String> = None;
        if is_bare_receipt && window.kind != WindowKind::Full && !partial_tail_warning {
            let footer = format_directional_footer(self.local_read_path, &metadata_window);
            if !footer.is_empty() {
                output_text.push_str(&format!("\n\n{footer}"));
                body_footer = Some(footer);
            }
        }
        if raw_selector && window.kind != WindowKind::Full {
            output_text.push_str(&format!("\n\n{}", format_raw_read_cap_notice(max_bytes_for_read, self.file_size, direction)));
        }
        if !is_bare_receipt && window.kind == WindowKind::Full && limit.is_some() && start_line < window_end && window_end < total_file_lines {
            output_text.push_str(&format!("\n\n[{} more lines in file. Use :{} to continue]", total_file_lines - window_end, window_end + 1));
        }

        let mut details = Map::new();
        details.insert("resolvedPath".into(), json!(self.absolute_path));
        let shown_start = window.head.as_ref().or(window.tail.as_ref()).map_or(start_line + 1, |s| s.start_line);
        details.insert("displayContent".into(), display_content(&raw_window, shown_start));
        if let Some(result) = &window_result {
            details.insert("truncation".into(), result.to_json());
        }
        details.insert("spillEligible".into(), json!(!is_bare_receipt && !selected_content.is_empty() && !directional_partial));

        ResultBuilder::new(details)
            .text(output_text)
            .body_truncation_footer(body_footer)
            .source_path(self.absolute_path)
            .truncation_windows(&metadata_window, &WindowOptions { notice_owner_body: is_bare_receipt, range_base_window: offset.is_some(), ..Default::default() })
            .column_truncated(column_truncated)
            .done()
    }

    /// 다중 범위(`:5-16,960-973`). 원본 `#readLocalFileMultiRange`(`read.ts:2007`).
    fn multi_range(&self, ranges: &[LineRange], raw_selector: bool) -> ToolResult {
        let direction = self.explicit_direction.unwrap_or(Direction::Head);
        if direction != Direction::Head {
            return self.multi_range_in_memory(ranges, raw_selector, direction);
        }
        let should_add_hash_lines = !raw_selector && self.display.hash_lines;
        let should_add_line_numbers = !raw_selector && !should_add_hash_lines && self.display.line_numbers;
        let mut blocks: Vec<String> = Vec::new();
        let mut notices: Vec<String> = Vec::new();
        let mut column_truncated = 0usize;
        let mut content_line_count = 0usize;
        for range in ranges {
            let range_start = range.start - 1;
            let requested_length = range.end.map_or(DEFAULT_LIMIT, |end| end + 1 - range.start);
            let max_lines = requested_length.min(DEFAULT_MAX_LINES);
            let max_bytes_for_read = DEFAULT_MAX_BYTES.max(max_lines * 512);
            let stream = stream_lines(self.bytes, range_start, max_lines, max_bytes_for_read, Collect::Head, None);
            if range_start >= stream.total_file_lines {
                notices.push(format!("[Range {} is beyond end of file ({} lines total); skipped]", range_bound(range), stream.total_file_lines));
                continue;
            }
            let mut collected_lines = stream.lines;
            if !raw_selector && !should_add_hash_lines {
                let (clipped, was_truncated) = truncate_text_columns(&collected_lines.join("\n"), MAX_COLUMNS);
                if was_truncated {
                    collected_lines = clipped.split('\n').map(str::to_string).collect();
                    column_truncated = MAX_COLUMNS;
                }
            }
            content_line_count += collected_lines.len();
            blocks.push(format_text_with_mode(&collected_lines.join("\n"), range.start, should_add_hash_lines, should_add_line_numbers));
        }
        let mut output_text = blocks.join("\n\n…\n\n");
        if !notices.is_empty() {
            output_text = if output_text.is_empty() { notices.join("\n") } else { format!("{output_text}\n{}", notices.join("\n")) };
        }
        let mut details = Map::new();
        details.insert("spillEligible".into(), json!(content_line_count > 0));
        ResultBuilder::new(details).text(output_text).source_path(self.absolute_path).column_truncated(column_truncated).done()
    }

    /// 방향이 `head`가 아닌 다중 범위. 원본 `#buildInMemoryMultiRangeResult`(`read.ts:1878`): 범위마다 창을 따로 고른다.
    fn multi_range_in_memory(&self, ranges: &[LineRange], raw_selector: bool, direction: Direction) -> ToolResult {
        let text = String::from_utf8_lossy(self.bytes);
        let all_lines: Vec<&str> = text.split('\n').collect();
        let total_lines = all_lines.len();
        let should_add_hash_lines = !raw_selector && self.display.hash_lines;
        let should_add_line_numbers = !raw_selector && !should_add_hash_lines && self.display.line_numbers;
        let max_columns = if raw_selector { 0 } else { MAX_COLUMNS };
        let mut column_truncated = false;
        let mut parts: Vec<String> = Vec::new();
        let mut notices: Vec<String> = Vec::new();
        let mut has_partial_segment = false;
        for range in ranges {
            if range.start > total_lines {
                notices.push(format!("[Range {} is beyond end of file ({total_lines} lines total); skipped]", range_bound(range)));
                continue;
            }
            let effective_end = range.end.unwrap_or(total_lines).min(total_lines);
            let block_lines = all_lines.get(range.start - 1..effective_end).unwrap_or_default();
            let block_text = block_lines.join("\n");
            let requested_length = range.end.map_or(DEFAULT_LIMIT, |end| end + 1 - range.start);
            let block_max_lines = requested_length.min(DEFAULT_MAX_LINES);
            let block_max_bytes = DEFAULT_MAX_BYTES.max(block_max_lines * 512);
            let window = select_read_window(&block_text, block_lines, direction, block_max_lines, block_max_bytes).rebased(isize::try_from(range.start - 1).unwrap_or(isize::MAX));
            has_partial_segment |= window.has_partial_segment();
            let mut block_output = render_window_with(&window, should_add_hash_lines, should_add_line_numbers, max_columns, false, &mut column_truncated);
            if let Some(partial) = window.partial_tail() {
                // 원본은 안내문의 경로로 `sourcePath`(절대 경로)를 쓴다.
                block_output = if should_add_hash_lines {
                    format_oversized_line_warning(self.absolute_path, partial.start_line, partial.source_line_bytes.unwrap_or(partial.bytes), block_max_bytes, total_lines)
                } else {
                    format!("{block_output}\n\n{}", format_directional_footer(self.absolute_path, &window))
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
        let mut details = Map::new();
        details.insert("resolvedPath".into(), json!(self.absolute_path));
        details.insert("spillEligible".into(), json!(!parts.is_empty() && !has_partial_segment));
        ResultBuilder::new(details).text(final_text).source_path(self.absolute_path).column_truncated(if column_truncated { MAX_COLUMNS } else { 0 }).done()
    }
}

fn range_bound(range: &LineRange) -> String {
    match range.end {
        Some(end) => format!("{}-{end}", range.start),
        None => range.start.to_string(),
    }
}

// ─── 이미지·디렉터리 ─────────────────────────────────────────────────────

pub(crate) fn sniff_image(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

/// 디렉터리 목록용 훑기. 원본 `listWorkspace({ maxDepth: 2, hidden: true, gitignore: false })`
/// (`crates/pi-natives/src/workspace.rs`): 숨김 항목을 보이고 gitignore를 보지 않으며, 심링크를 따라가지 않고,
/// 제외 디렉터리(`node_modules`, `.git`, 빌드 산출물…)로는 내려가지 않는다. 읽지 못하는 하위 디렉터리는 건너뛴다.
fn scan_dir(dir: &Path, rel: &str, depth: usize, entries: &mut BTreeMap<String, TreeEntry>, truncated: &mut bool) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let child_rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        // `DirEntry::metadata`는 심링크를 따라가지 않는다. 심링크는 디렉터리로 치지 않는다(원본 `FileType::Symlink`).
        let Ok(meta) = entry.metadata() else { continue };
        let is_dir = meta.is_dir();
        if is_excluded(&child_rel, is_dir) {
            continue;
        }
        let mtime_ms = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
        if is_dir && depth < DIR_MAX_DEPTH {
            let _ = scan_dir(&entry.path(), &child_rel, depth + 1, entries, truncated);
        }
        entries.insert(child_rel, TreeEntry { is_dir, mtime_ms, size: if meta.is_file() { meta.len() } else { 0 } });
        if entries.len() > MAX_ENTRIES {
            entries.pop_last();
            *truncated = true;
        }
    }
    Ok(())
}

/// 원본 `#readDirectory`(`read.ts:3602`).
fn read_directory(abs: &Path, parsed: &ParsedSel, explicit_direction: Option<Direction>) -> Result<ToolResult, ToolError> {
    if matches!(parsed, ParsedSel::Lines { ranges, .. } if ranges.len() > 1) {
        return Err(ToolError::new("Multi-range line selectors are not supported for directory listings."));
    }
    let mut entries = BTreeMap::new();
    let mut scan_truncated = false;
    // 원본 `buildDirectoryTree`는 훑기가 실패하면 빈 트리를 돌려준다(`workspace-tree.ts:84-86`). 그대로 따른다.
    if scan_dir(abs, "", 1, &mut entries, &mut scan_truncated).is_err() {
        entries.clear();
    }
    // 원본 `selToOffsetLimit`: 끝이 있는 줄 범위면 그 길이가 트리의 줄 한도가 된다(시작 줄은 쓰지 않는다).
    let limits = TreeLimits { per_dir_limit: Some(DIR_CHILD_LIMIT), root_limit: None, line_cap: parsed.offset_limit().1 };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let tree = assemble(&entries, limits, scan_truncated, now_ms);
    let source = if tree.total_lines <= 1 { "(empty directory)".to_string() } else { tree.rendered };
    let source_lines: Vec<&str> = source.split('\n').collect();
    let direction = explicit_direction.unwrap_or(Direction::Head);
    let window = select_read_window(&source, &source_lines, direction, RECEIPT_LINES, RECEIPT_BYTES);
    let segments = window.segments();
    let shown_bytes = segments.iter().map(|s| s.bytes).sum::<usize>() + segments.len().saturating_sub(1);
    let mut output = render_read_window(&window, false, false, 0);
    let abs_text = abs.to_string_lossy();
    if window.kind != WindowKind::Full || tree.truncated {
        output.push_str(&format!(
            "\n\n[Listing truncated at {} lines / {} KiB{}; read a deeper subpath (e.g. {abs_text}/<subdir>) to narrow the view]",
            window.output_lines(),
            kib(shown_bytes),
            retained_part(direction, "lines")
        ));
    }
    let directional = window.kind != WindowKind::Full && direction != Direction::Head;
    let mut details = Map::new();
    details.insert("isDirectory".into(), json!(true));
    details.insert("spillEligible".into(), json!(false));
    details.insert("resolvedPath".into(), json!(abs_text));
    if directional {
        details.insert("truncation".into(), window.to_result(&source).to_json());
    }
    let mut builder = ResultBuilder::new(details).text(output).source_path(abs_text.as_ref());
    if directional {
        builder = builder.truncation_windows(&window, &WindowOptions { notice_owner_body: true, max_bytes: Some(RECEIPT_BYTES), ..Default::default() });
    }
    Ok(builder.done())
}

/// `local://` 루트 목록(원본 `buildListing`).
fn local_listing(root: &Path) -> ToolResult {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&entry.path(), &path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, "", &mut files);
    files.sort();
    let list = if files.is_empty() { "(empty)".to_string() } else { files.iter().map(|f| format!("- [{f}](local://{f})")).collect::<Vec<_>>().join("\n") };
    let n = files.len();
    let content = format!(
        "# Local\n\nSession-scoped scratch space for large intermediate data, subagent handoffs, and reusable planning artifacts.\n\nRoot: {}\n\n{n} file{} available:\n\n{list}\n",
        root.display(),
        if n == 1 { "" } else { "s" }
    );
    let mut details = Map::new();
    details.insert("spillEligible".into(), json!(false));
    ResultBuilder::new(details).text(content).done()
}

/// `local://` 읽기: 주소를 세션 루트 밑 파일로 풀어 일반 읽기로 돌리고 출처를 내부 주소로 바꾼다.
fn read_local(cwd: &Path, scope: Option<&SessionScope>, url_arg: &str, explicit_direction: Option<Direction>, display: DisplayMode) -> Result<ToolResult, ToolError> {
    let (url, sel) = split_path_and_sel(url_arg);
    let abs = crate::local::resolve_local(scope, url)?;
    let url = crate::local::normalize_local_scheme(url);
    if scope.is_some_and(|s| abs == s.local_root()) {
        return Ok(local_listing(&abs));
    }
    if std::fs::symlink_metadata(&abs).is_err() {
        return Err(ToolError::new(format!("Local file not found: {url}")));
    }
    let abs_text = abs.to_string_lossy().into_owned();
    let arg = if sel.is_empty() { abs_text } else { format!("{abs_text}:{sel}") };
    let mut result = read_blocking(cwd, None, &arg, explicit_direction, display)?;
    if let Some(Value::Object(details)) = result.details.as_mut() {
        details.insert("contentType".into(), json!(if url.ends_with(".md") { "text/markdown" } else if url.ends_with(".json") { "application/json" } else { "text/plain" }));
        if let Some(source) = details.get_mut("meta").and_then(|m| m.get_mut("source")) {
            *source = json!({"type": "internal", "value": url});
        }
    }
    Ok(result)
}

/// `agent://<id>` 읽기(원본 `agent-protocol.ts`): 부모 산출물 폴더의 선택자·출력·메타를 검증해 읽는다.
/// 경로·`?q=` 추출(원본 `json-query`)은 이식되지 않아 오류로 거절한다.
fn read_agent(cwd: &Path, artifacts: Option<&Path>, url_arg: &str, explicit_direction: Option<Direction>, display: DisplayMode) -> Result<ToolResult, ToolError> {
    use sha2::{Digest, Sha256};
    let (url, sel) = split_path_and_sel(url_arg);
    let rest = &url["agent://".len()..];
    let (id, tail) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if id.is_empty() {
        return Err(ToolError::new("agent:// URL requires an output ID: agent://<id>"));
    }
    if id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err(ToolError::new(format!("agent://{id} invalid id: path separators are not allowed")));
    }
    if !tail.is_empty() && tail != "/" && tail != "?q=" {
        return Err(ToolError::new("agent:// JSON extraction (path or ?q=) is not supported in this build"));
    }
    let Some(dir) = artifacts else { return Err(ToolError::new("No session - agent outputs unavailable")) };
    if std::fs::metadata(dir).is_err() {
        return Err(ToolError::new("No artifacts directory found"));
    }
    let malformed = |what: &str| ToolError::new(format!("agent://{id} {what}"));
    let selector_path = dir.join(format!("{id}.md.selector.json"));
    let selector: Option<Value> = match std::fs::read_to_string(&selector_path) {
        Ok(raw) => {
            let v: Value = serde_json::from_str(&raw).map_err(|_| malformed("malformed output selector"))?;
            let safe = |k: &str| v.get(k).and_then(Value::as_str).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))).map(str::to_string);
            let (Some(out), Some(meta)) = (safe("outputFilename"), safe("metadataFilename")) else { return Err(malformed("malformed output selector")) };
            if !(out.starts_with(&format!("{id}.md.")) && out.ends_with(".output") && meta == format!("{out}.meta.json")) {
                return Err(malformed("malformed output selector"));
            }
            Some(v)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(ToolError::new(e.to_string())),
    };
    let (found, meta_path) = match &selector {
        Some(v) => (dir.join(v["outputFilename"].as_str().unwrap_or_default()), dir.join(v["metadataFilename"].as_str().unwrap_or_default())),
        None => (dir.join(format!("{id}.md")), dir.join(format!("{id}.md.meta.json"))),
    };
    let bytes = match std::fs::read(&found) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ToolError::new(format!("agent://{id} not found"))),
        Err(e) => return Err(ToolError::new(e.to_string())),
    };
    let meta_raw = match std::fs::read_to_string(&meta_path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(malformed("missing metadata")),
        Err(e) => return Err(ToolError::new(e.to_string())),
    };
    let meta: Value = serde_json::from_str(&meta_raw).map_err(|_| malformed("malformed metadata"))?;
    let valid = meta["id"] == json!(id) && meta["kind"] == json!("agent-output") && meta["sizeBytes"].is_number() && meta["lineCount"].is_number() && meta["sha256"].is_string() && meta["createdAt"].is_string();
    if !valid {
        return Err(malformed("malformed metadata"));
    }
    if meta["sizeBytes"].as_u64() != Some(bytes.len() as u64) {
        return Err(malformed("size mismatch"));
    }
    let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let sha = hex(&Sha256::digest(&bytes));
    if meta["sha256"].as_str() != Some(sha.as_str()) {
        return Err(malformed("hash mismatch"));
    }
    if let Some(v) = &selector {
        let ok = v["outputSizeBytes"].as_u64() == Some(bytes.len() as u64)
            && v["outputSha256"].as_str() == Some(sha.as_str())
            && v["metadataSizeBytes"].as_u64() == Some(meta_raw.len() as u64)
            && v["metadataSha256"].as_str() == Some(hex(&Sha256::digest(meta_raw.as_bytes())).as_str());
        if !ok {
            return Err(malformed("selected generation mismatch"));
        }
    }
    let abs_text = found.to_string_lossy().into_owned();
    let arg = if sel.is_empty() { abs_text } else { format!("{abs_text}:{sel}") };
    let mut result = read_blocking(cwd, None, &arg, explicit_direction, display)?;
    if let Some(Value::Object(details)) = result.details.as_mut() {
        details.insert("contentType".into(), json!("text/markdown"));
        if let Some(source) = details.get_mut("meta").and_then(|m| m.get_mut("source")) {
            *source = json!({"type": "internal", "value": format!("agent://{id}")});
        }
    }
    Ok(result)
}

fn read_blocking(cwd: &Path, scope: Option<&SessionScope>, raw_arg: &str, explicit_direction: Option<Direction>, display: DisplayMode) -> Result<ToolResult, ToolError> {
    if crate::local::is_local(raw_arg) {
        return read_local(cwd, scope, &crate::local::normalize_local_scheme(raw_arg), explicit_direction, display);
    }
    let expanded = expand_path(raw_arg);
    // 원본 `execute`의 순서: 아카이브 → SQLite → 로컬 파일(`read.ts:2766-2790`).
    if let Some(result) = read_archive_exec::try_read(cwd, &expanded, explicit_direction, display) {
        return result;
    }
    if let Some(result) = read_sqlite_exec::try_read(cwd, &expanded, explicit_direction) {
        return result;
    }
    // 원본 `splitPathAndSel(readPath)`: 경로 전체가 실제 파일이어도(`a:50`이라는 이름) 선택자를 먼저 떼어 낸다(`gjc read 'a:50'` → `Path 'a' not found`).
    let (path_part, sel_part) = split_path_and_sel(&expanded);
    let parsed = parse_sel(sel_part)?;
    let abs = resolve_path(cwd, path_part);
    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(20) => {
            // 디스크에 없어도 클라이언트의 편집기 버퍼에는 있을 수 있다(원본 `#readMissingPathThroughBridge`).
            if parsed != ParsedSel::Conflicts
                && let Some(read) = crate::bridge::read_through(&abs.to_string_lossy())
            {
                match read {
                    Ok(text) => return Ok(read_client_text(&text, path_part, &abs, &parsed, explicit_direction, display)),
                    Err(error) if !error.unavailable => return Err(ToolError::new(error.message)),
                    Err(_) => {}
                }
            }
            return Err(ToolError::new(format!("Path '{path_part}' not found")));
        }
        Err(e) => return Err(ToolError::new(format!("Cannot read '{path_part}': {e}"))),
    };
    if meta.is_dir() {
        return read_directory(&abs, &parsed, explicit_direction);
    }
    if parsed == ParsedSel::Conflicts {
        return Err(ToolError::new("The `:conflicts` selector is not supported by this build."));
    }
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let abs_text = abs.to_string_lossy();
    let io_err = |e: std::io::Error| ToolError::new(format!("Cannot read '{path_part}': {e}"));
    let mut file = std::fs::File::open(&abs).map_err(io_err)?;
    let mut bytes = Vec::with_capacity(size.min(64 * 1024 * 1024));
    file.by_ref().take(8192).read_to_end(&mut bytes).map_err(io_err)?;
    if let Some(mime) = sniff_image(&bytes) {
        if explicit_direction.is_some_and(|d| d != Direction::Head) {
            return Err(ToolError::new("Explicit truncation for image reads is not yet supported."));
        }
        if size > MAX_IMAGE_BYTES {
            return Err(ToolError::new(format!("Image file too large: {} exceeds {} limit.", format_bytes(size), format_bytes(MAX_IMAGE_BYTES))));
        }
        file.read_to_end(&mut bytes).map_err(io_err)?;
        // 원본 `transformImageInputBytes`: `images.autoResize`면 모델 크기로 줄이고, 크기가 바뀌었으면 좌표 안내를 덧붙인다.
        let (bytes, mime, note) = if display.auto_resize_images {
            let fitted = crate::image_resize::fit(bytes, mime);
            let note = fitted.resized.and_then(|(ow, oh, w, h)| crate::image_resize::dimension_note((ow, oh), (w, h)));
            (fitted.bytes, fitted.mime, note)
        } else {
            (bytes, mime, None)
        };
        let text = match note {
            Some(note) => format!("Read image file [{mime}]\n{note}"),
            None => format!("Read image file [{mime}]"),
        };
        let content = vec![UserContentBlock::text(text), UserContentBlock::Image(ImageContent { data: STANDARD.encode(&bytes), mime_type: mime.to_string() })];
        return Ok(ResultBuilder::new(Map::new()).content(content).source_path(abs_text.as_ref()).done());
    }
    if let Some(ext) = abs.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase)
        && let Some(result) = read_doc_exec::try_read(&abs, path_part, &ext, &parsed, explicit_direction, display)
    {
        return result;
    }
    // 클라이언트가 읽기를 위임받았으면 편집기 버퍼의 글이 기준이다(원본 `read.ts` 3030). 전송 경로가 없을 때만 디스크로 물러선다.
    if let Some(read) = crate::bridge::read_through(&abs_text) {
        match read {
            Ok(text) => return Ok(read_client_text(&text, path_part, &abs, &parsed, explicit_direction, display)),
            Err(error) if !error.unavailable => return Err(ToolError::new(error.message)),
            Err(_) => {}
        }
    }
    file.read_to_end(&mut bytes).map_err(io_err)?;
    let reader = TextRead { bytes: &bytes, file_size: size, local_read_path: path_part, absolute_path: abs_text.as_ref(), display, explicit_direction };
    Ok(match &parsed {
        ParsedSel::Lines { ranges, raw } if ranges.len() > 1 => reader.multi_range(ranges, *raw),
        other => reader.single(other),
    })
}

/// 클라이언트가 준 글을 디스크 파일처럼 보여 준다.
fn read_client_text(text: &str, path_part: &str, abs: &Path, parsed: &ParsedSel, explicit_direction: Option<Direction>, display: DisplayMode) -> ToolResult {
    let abs_text = abs.to_string_lossy();
    let reader = TextRead { bytes: text.as_bytes(), file_size: text.len(), local_read_path: path_part, absolute_path: abs_text.as_ref(), display, explicit_direction };
    match parsed {
        ParsedSel::Lines { ranges, raw } if ranges.len() > 1 => reader.multi_range(ranges, *raw),
        other => reader.single(other),
    }
}

impl ReadTool {
    /// 지금의 표시 모드: 세션 상태가 있으면 `resolveFileDisplayMode`, 없으면 고정 필드.
    fn display_mode(&self) -> DisplayMode {
        match &self.ctx {
            Some(ctx) => {
                let d = ctx.display(crate::edit_mode::DisplayOptions::default());
                DisplayMode { hash_lines: d.hash_lines, line_numbers: d.line_numbers, summary: ctx.settings().read_summary, immutable_numbers: ctx.display(crate::edit_mode::DisplayOptions { raw: false, immutable: true }).line_numbers, fetch_enabled: ctx.settings().fetch_enabled, auto_resize_images: ctx.settings().auto_resize_images }
            }
            None => DisplayMode { hash_lines: self.hash_lines, line_numbers: self.line_numbers, summary: ReadSummarySettings::default(), immutable_numbers: false, fetch_enabled: true, auto_resize_images: true },
        }
    }
}

impl AgentTool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        static CACHE: crate::edit_mode::DescriptionCache = [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
        let display = self.display_mode();
        crate::edit_mode::display_description(
            &CACHE,
            DESCRIPTION,
            "- Reading a file with an explicit selector returns lines prefixed with `line+hash` anchors",
            "- Reading a file with an explicit selector returns lines prefixed with line numbers: `41|def alpha():`.",
            crate::edit_mode::FileDisplayMode { hash_lines: display.hash_lines, line_numbers: display.line_numbers },
        )
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"_i": {"type": "string"}, "path": {"type": "string", "description": "path or url; append :<sel> for line ranges or raw mode (e.g. \"src/foo.ts:50-100\")"}, "truncation": {"description": "which end of an over-budget result to keep: head | last | both. Route defaults are route-aware: read.truncation is consulted for bare local and archive-member routes (factory default: last), while URL, converted, directory, range, internal, and other routes default to head. SQLite row, schema, and query reads ignore this parameter; raw reads honor explicit directions.", "type": "string", "enum": ["head", "last", "both"]}}, "required": ["path"], "additionalProperties": false})
    }

    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let path = req_str(&args, "path")?.to_string();
            let direction = match args.get("truncation").and_then(Value::as_str) {
                None => None,
                Some(s) => Some(Direction::parse(s).ok_or_else(|| ToolError::new(format!("Invalid truncation: {s}. Expected head, last, or both.")))?),
            };
            let cwd = ctx.cwd.clone();
            let scope = ctx.scope.clone();
            // 원본 `resolveFileDisplayMode`: hashline이 켜지면 일반 줄 번호는 쓰지 않는다.
            let display = self.display_mode();
            let call_id = tool_call_id.to_string();
            let artifacts = ctx.artifacts_dir.clone();
            tokio::task::spawn_blocking(move || {
                crate::bridge::with_call(&call_id, || {
                    if path.as_bytes().get(..8).is_some_and(|head| head.eq_ignore_ascii_case(b"agent:\x2f\x2f")) {
                        read_agent(&cwd, artifacts.as_deref(), &path, direction, display)
                    } else if read_rule::is_rule_url(&path) {
                        read_rule::read_rule(&path, direction, display)
                    } else if let Some(result) = read_url::try_read(&cwd, &path, artifacts.as_deref(), direction, display.fetch_enabled, display) {
                        result
                    } else {
                        read_blocking(&cwd, scope.as_deref(), &path, direction, display)
                    }
                })
            })
            .await
            .map_err(join_err)?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::meta::{SpillConfig, finish_result};

    /// 도구를 돌리고 결과 마무리(`meta`에서 만든 안내 붙이기)까지 건 글을 돌려준다. 모델이 받는 글이 이것이다.
    async fn read_with(tool: &ReadTool, dir: &Path, args: Value) -> Result<String, ToolError> {
        let result = tool.execute("t", args, ToolContext::new(dir)).await?;
        Ok(finish_result(result, "read", None, &SpillConfig::default()).joined_text())
    }

    /// 마무리까지 건 결과의 `details`.
    async fn details_of(dir: &Path, args: Value) -> Value {
        let result = ReadTool::default().execute("t", args, ToolContext::new(dir)).await.unwrap();
        finish_result(result, "read", None, &SpillConfig::default()).details.unwrap()
    }

    /// 앵커 없는 일반 출력(hashline 끔).
    fn plain() -> ReadTool {
        ReadTool { ctx: None, line_numbers: false, hash_lines: false }
    }

    async fn read(dir: &Path, path: &str) -> Result<String, ToolError> {
        read_with(&plain(), dir, json!({ "path": path })).await
    }

    /// hashline 기본값 그대로 읽는다.
    fn agent_url(id: &str) -> String {
        format!("agent:{}{id}", "//")
    }

    #[test]
    fn agent_주소는_선택자와_메타를_검증해_읽는다() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let out = "0-A.md.u1.output";
        let body = "{\n  \"ok\": true\n}";
        std::fs::write(dir.path().join(out), body).unwrap();
        let sha: String = Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let meta = serde_json::to_string_pretty(&json!({"id": "0-A", "kind": "agent-output", "sizeBytes": body.len(), "lineCount": 3, "sha256": sha, "createdAt": "t"})).unwrap();
        std::fs::write(dir.path().join(format!("{out}.meta.json")), &meta).unwrap();
        let msha: String = Sha256::digest(meta.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let sel = json!({"outputFilename": out, "metadataFilename": format!("{out}.meta.json"), "outputSizeBytes": body.len(), "outputSha256": sha, "metadataSizeBytes": meta.len(), "metadataSha256": msha});
        std::fs::write(dir.path().join("0-A.md.selector.json"), sel.to_string()).unwrap();
        let r = read_agent(dir.path(), Some(dir.path()), &agent_url("0-A"), None, DisplayMode { hash_lines: false, line_numbers: false, summary: ReadSummarySettings::default(), immutable_numbers: false, fetch_enabled: true, auto_resize_images: true }).unwrap();
        assert!(r.joined_text().contains("\"ok\": true"));
        std::fs::write(dir.path().join(out), "x").unwrap();
        let e = read_agent(dir.path(), Some(dir.path()), &agent_url("0-A"), None, DisplayMode { hash_lines: false, line_numbers: false, summary: ReadSummarySettings::default(), immutable_numbers: false, fetch_enabled: true, auto_resize_images: true }).unwrap_err();
        assert!(e.to_string().ends_with("size mismatch"), "{e}");
        let e = read_agent(dir.path(), Some(dir.path()), &agent_url("0-B"), None, DisplayMode { hash_lines: false, line_numbers: false, summary: ReadSummarySettings::default(), immutable_numbers: false, fetch_enabled: true, auto_resize_images: true }).unwrap_err();
        assert!(e.to_string().ends_with("not found"), "{e}");
        let e = read_agent(dir.path(), None, &agent_url("0-A"), None, DisplayMode { hash_lines: false, line_numbers: false, summary: ReadSummarySettings::default(), immutable_numbers: false, fetch_enabled: true, auto_resize_images: true }).unwrap_err();
        assert_eq!(e.to_string(), "No session - agent outputs unavailable");
    }

    async fn read_hl(dir: &Path, args: Value) -> Result<String, ToolError> {
        read_with(&ReadTool::default(), dir, args).await
    }

    /// capture.py 시나리오의 대상 파일: `line N 한글\n` 300줄.
    fn parity_file(dir: &Path) {
        let body: String = (1..=300).map(|i| format!("line {i} 한글\n")).collect();
        std::fs::write(dir.join("data.txt"), body).unwrap();
    }

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line{i}\n")).collect()
    }

    #[test]
    fn 클라이언트_글은_같은_내용의_디스크_파일과_같게_보인다() {
        let d = tempfile::tempdir().unwrap();
        let text = "첫줄\n둘째줄\n셋째줄\n";
        std::fs::write(d.path().join("f.txt"), text).unwrap();
        let display = DisplayMode { hash_lines: true, line_numbers: false, summary: ReadSummarySettings::default(), immutable_numbers: false, fetch_enabled: true, auto_resize_images: true };
        for arg in ["f.txt", "f.txt:2-3", "f.txt:raw"] {
            let disk = read_blocking(d.path(), None, arg, None, display).unwrap();
            let (path_part, sel) = split_path_and_sel(arg);
            let parsed = parse_sel(sel).unwrap();
            let abs = d.path().join(path_part);
            let client = read_client_text(text, path_part, &abs, &parsed, None, display);
            assert_eq!(client.joined_text(), disk.joined_text(), "{arg}");
            assert_eq!(client.details, disk.details, "{arg}");
        }
    }

    #[tokio::test]
    async fn small_file_is_returned_whole() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "x\ny\n").unwrap();
        assert_eq!(read(d.path(), "a.txt").await.unwrap(), "x\ny\n");
    }

    #[tokio::test]
    async fn missing_path_error() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read(d.path(), "nope.txt").await.unwrap_err().0, "Path 'nope.txt' not found");
    }

    #[tokio::test]
    async fn bare_read_of_long_file_keeps_last_lines_with_footer() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("big.txt"), numbered(200)).unwrap();
        let out = read(d.path(), "big.txt").await.unwrap();
        assert!(out.starts_with("line152\n"), "{out}");
        assert!(out.contains("line200\n\n\n[Showing last 50 of 201 lines (lines 152-201, ~1 KiB); omitted lines 1-151; re-read big.txt:1-201 or big.txt:raw for the full file]"), "{out}");
    }

    #[tokio::test]
    async fn explicit_head_truncation_shows_first_lines() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("big.txt"), numbered(200)).unwrap();
        let out = read_with(&plain(), d.path(), json!({"path": "big.txt", "truncation": "head"})).await.unwrap();
        assert!(out.starts_with("line1\nline2\n"), "{out}");
        assert!(out.contains("[Showing first 50 of 201 lines (~1 KiB); re-read big.txt:1-201 or big.txt:raw for the full file]"), "{out}");
    }

    #[tokio::test]
    async fn both_truncation_keeps_head_and_tail() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("big.txt"), numbered(200)).unwrap();
        let out = read_with(&plain(), d.path(), json!({"path": "big.txt", "truncation": "both"})).await.unwrap();
        assert!(out.starts_with("line1\n") && out.contains("line200"), "{out}");
        assert!(out.contains("elided"), "{out}");
        assert!(out.contains("omitted lines 26-176"), "{out}");
    }

    #[tokio::test]
    async fn range_selector_adds_context_and_continue_hint() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), numbered(100)).unwrap();
        // :50-52 → 앞 1줄 + 범위 3줄 + 뒤 3줄
        let out = read(d.path(), "f.txt:50-52").await.unwrap();
        assert!(out.starts_with("line49\nline50\nline51\nline52\nline53\nline54\nline55"), "{out}");
        assert!(out.ends_with("[Showing lines 49-55 of 101. Use :56 to continue]"), "{out}");
        // 첫 줄 시작이면 앞 컨텍스트 없음
        let out = read(d.path(), "f.txt:1-2").await.unwrap();
        assert!(out.starts_with("line1\nline2\nline3\nline4\nline5\n\n[Showing lines 1-5 of 101. Use :6 to continue]"), "{out}");
    }

    #[tokio::test]
    async fn open_range_reads_default_limit_then_hints() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), numbered(1000)).unwrap();
        let out = read(d.path(), "f.txt:100").await.unwrap();
        assert!(out.starts_with("line99\nline100\n"), "{out}");
        assert!(out.contains("line399\n") && !out.contains("line400\n"), "{out}");
        assert!(out.ends_with("[Showing lines 99-399 of 1001. Use :400 to continue]"), "{out}");
    }

    #[tokio::test]
    async fn plus_count_and_single_line_ranges() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), numbered(100)).unwrap();
        let out = read(d.path(), "f.txt:20+1").await.unwrap();
        assert_eq!(out, "line19\nline20\nline21\nline22\nline23\n\n[Showing lines 19-23 of 101. Use :24 to continue]");
        // 원본은 raw와 범위를 합치면 범위의 끝을 쓰지 않는다: 앞 문맥 1줄부터 파일 끝까지 읽는다.
        let out = read(d.path(), "f.txt:raw:20+1").await.unwrap();
        let want: String = (19..=100).map(|i| format!("line{i}\n")).collect();
        assert_eq!(out, want);
    }

    #[tokio::test]
    async fn multi_range_merges_overlaps_and_skips_out_of_range() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), numbered(30)).unwrap();
        let out = read(d.path(), "f.txt:raw:2-3,3-4,10-11,500-501").await.unwrap();
        assert_eq!(out, "line2\nline3\nline4\n\n…\n\nline10\nline11\n[Range 500-501 is beyond end of file (31 lines total); skipped]");
        // 다중 범위에는 앞뒤 문맥을 붙이지 않는다. 범위가 하나로 합쳐지면 한 범위 읽기와 같다.
        let out = read_hl(d.path(), json!({"path": "f.txt:5-6,20-21"})).await.unwrap();
        assert_eq!(out.lines().filter(|l| !l.is_empty() && *l != "…").count(), 4, "{out}");
        let merged = read(d.path(), "f.txt:5-7,6-9").await.unwrap();
        assert_eq!(merged, read(d.path(), "f.txt:5-9").await.unwrap());
    }

    #[tokio::test]
    async fn selector_errors_and_beyond_eof() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), numbered(3)).unwrap();
        assert_eq!(read(d.path(), "f.txt:0").await.unwrap_err().0, "Line selector 0 is invalid; lines are 1-indexed. Use :1.");
        assert_eq!(read(d.path(), "f.txt:9-3").await.unwrap_err().0, "Invalid range 9-3: end must be >= start.");
        assert_eq!(read(d.path(), "f.txt:5+0").await.unwrap_err().0, "Invalid range 5+0: count must be >= 1.");
        assert_eq!(read(d.path(), "f.txt:10").await.unwrap(), "Line 10 is beyond end of file (4 lines total). Use :1 to read from the start, or :4 to read the last line.");
        std::fs::write(d.path().join("empty.txt"), "").unwrap();
        // 원본은 빈 파일도 한 줄로 센다.
        assert_eq!(read(d.path(), "empty.txt:2").await.unwrap(), "Line 2 is beyond end of file (1 lines total). Use :1 to read from the start, or :1 to read the last line.");
    }

    #[tokio::test]
    async fn line_number_mode_prefixes_with_real_line_numbers() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), numbered(10)).unwrap();
        let tool = ReadTool { ctx: None, line_numbers: true, hash_lines: false };
        let out = read_with(&tool, d.path(), json!({"path": "f.txt:5-6"})).await.unwrap();
        assert!(out.starts_with("4|line4\n5|line5\n6|line6\n7|line7"), "{out}");
        let raw = read_with(&tool, d.path(), json!({"path": "f.txt:raw:5-6"})).await.unwrap();
        assert_eq!(raw, "line4\nline5\nline6\nline7\nline8\nline9\nline10\n", "raw에는 줄 번호를 붙이지 않는다");
    }

    #[tokio::test]
    async fn long_single_line_is_cut_at_utf8_boundary_in_tail_mode() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("one.txt"), "가".repeat(20_000)).unwrap();
        let out = read(d.path(), "one.txt").await.unwrap();
        assert!(out.contains("[Showing last "), "{out}");
        assert!(out.contains("of line 1 (line is 58.6KB)"), "{out}");
    }

    #[tokio::test]
    async fn raw_read_is_verbatim_without_column_cap() {
        let d = tempfile::tempdir().unwrap();
        let long = "x".repeat(2000);
        std::fs::write(d.path().join("w.txt"), format!("{long}\r\nb\n")).unwrap();
        let out = read(d.path(), "w.txt:raw").await.unwrap();
        assert_eq!(out, format!("{long}\r\nb\n"));
        let capped = read(d.path(), "w.txt").await.unwrap();
        assert!(capped.contains('…') && capped.ends_with("[Some lines truncated to 768 chars]"), "{capped}");
    }

    /// 파일의 수정 시각을 `secs`초 전으로 돌린다(나이 칸이 정해지게).
    fn age(path: &Path, secs: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        // 읽기 전용으로 열어도 수정 시각은 바꿀 수 있다(디렉터리는 쓰기로 열 수 없다).
        std::fs::File::open(path).unwrap().set_modified(t).unwrap();
    }

    #[tokio::test]
    async fn directory_listing_and_empty_directory() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("sub/inner")).unwrap();
        std::fs::write(d.path().join("sub/inner/x.txt"), "").unwrap();
        std::fs::write(d.path().join("top.txt"), "").unwrap();
        std::fs::write(d.path().join(".hidden"), "abc").unwrap();
        std::fs::create_dir(d.path().join(".git")).unwrap();
        std::fs::create_dir(d.path().join("target")).unwrap();
        std::fs::write(d.path().join("target/out.bin"), "").unwrap();
        let out = read(d.path(), ".").await.unwrap();
        let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
        assert_eq!(lines[0], ".");
        let names: Vec<&str> = lines.iter().map(|l| l.split("  ").find(|p| !p.is_empty()).unwrap_or(l).trim()).collect();
        for want in ["- sub/", "- top.txt", "- inner/", "- .hidden"] {
            assert!(names.contains(&want), "{want} 가 있어야 한다: {out}");
        }
        assert!(!out.contains("x.txt"), "깊이 2를 넘는 항목은 나오지 않는다: {out}");
        assert!(!out.contains(".git") && !out.contains("target"), "제외 디렉터리는 나오지 않는다: {out}");
        std::fs::create_dir(d.path().join("empty")).unwrap();
        assert_eq!(read(d.path(), "empty").await.unwrap(), "(empty directory)");
        let e = read(d.path(), "sub:1-2,5-6").await.unwrap_err();
        assert_eq!(e.0, "Multi-range line selectors are not supported for directory listings.");
    }

    #[tokio::test]
    async fn 디렉터리_목록은_크기와_나이_칸을_맞춰_낸다() {
        // 원본 실측(`parity/out/wire/anthropic/orig`의 read "." 결과)과 같은 모양.
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/new.txt"), "hello\n한글\n").unwrap();
        std::fs::write(d.path().join("data.txt"), vec![b'x'; 4690]).unwrap();
        age(&d.path().join("sub/new.txt"), 5);
        age(&d.path().join("sub"), 5);
        age(&d.path().join("data.txt"), 7200);
        let out = read(d.path(), ".").await.unwrap();
        assert_eq!(out, ".\n  - sub/                 just now\n    - new.txt  13B       just now\n  - data.txt   4.6KB     2h ago");
    }

    #[tokio::test]
    async fn 원본이_만드는_세션_폴더가_있으면_목록이_원본과_글자까지_같다() {
        // 원본은 작업 폴더에 `.gjc/_session-<id>/`를 만든다. 그 폴더를 같게 두면 `parity/out/wire/anthropic/orig`의
        // read "." 결과와 한 글자도 다르지 않다(칸 너비는 가장 긴 이름이 정한다).
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(".gjc/_session-01a1cd54-6a26-72dd-812b-0861fb2c7381")).unwrap();
        std::fs::write(d.path().join("data.txt"), vec![b'x'; 4688]).unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/new.txt"), "hello\n한글\n").unwrap();
        age(&d.path().join(".gjc/_session-01a1cd54-6a26-72dd-812b-0861fb2c7381"), 3);
        age(&d.path().join(".gjc"), 3);
        age(&d.path().join("data.txt"), 2);
        // 나이가 0초인 항목은 크기·나이 칸이 빠진다. 원본 실측에서는 모두 1초를 넘겼다.
        age(&d.path().join("sub/new.txt"), 1);
        age(&d.path().join("sub"), 1);
        let out = read(d.path(), ".").await.unwrap();
        let want = [
            ".",
            "  - sub/                                                        just now",
            "    - new.txt                                         13B       just now",
            "  - data.txt                                          4.6KB     just now",
            "  - .gjc/                                                       just now",
            "    - _session-01a1cd54-6a26-72dd-812b-0861fb2c7381/            just now",
        ]
        .join("\n");
        assert_eq!(out, want);
    }

    #[tokio::test]
    async fn 뿌리는_다_보이고_하위_디렉터리만_12개로_줄인다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        for i in 0..20 {
            std::fs::write(d.path().join(format!("f{i:02}.txt")), "").unwrap();
            std::fs::write(d.path().join(format!("sub/g{i:02}.txt")), "").unwrap();
        }
        let out = read(d.path(), ".").await.unwrap();
        assert_eq!(out.lines().filter(|l| l.starts_with("  - f")).count(), 20, "{out}");
        assert!(out.contains("    - … 8 more"), "{out}");
        assert!(!out.contains("\n  - … "), "뿌리에는 생략 표시가 없다: {out}");
        assert!(out.contains("[Listing truncated at "), "{out}");
    }

    #[tokio::test]
    async fn 끝이_있는_줄_범위는_목록의_줄_한도가_된다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        for i in 0..5 {
            std::fs::write(d.path().join(format!("sub/g{i}.txt")), "").unwrap();
        }
        std::fs::write(d.path().join("top.txt"), "").unwrap();
        let out = read(d.path(), ".:1-4").await.unwrap();
        let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
        // 8줄 → 목표 3줄: 깊이 2의 다섯 줄을 지우고 생략 줄을 붙인다.
        assert_eq!(lines.len(), 6, "{out}");
        assert_eq!(lines[3], "… (5 lines elided beyond depth/cap)", "{out}");
        assert!(lines[5].starts_with("[Listing truncated at 4 lines"), "{out}");
    }

    #[tokio::test]
    async fn image_is_returned_as_base64_block() {
        let d = tempfile::tempdir().unwrap();
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        std::fs::write(d.path().join("i.png"), &png).unwrap();
        let r = ReadTool::default().execute("t", json!({"path": "i.png"}), ToolContext::new(d.path())).await.unwrap();
        assert_eq!(r.content.len(), 2);
        match &r.content[1] {
            UserContentBlock::Image(img) => {
                assert_eq!(img.mime_type, "image/png");
                assert_eq!(STANDARD.decode(&img.data).unwrap(), png);
            }
            other => panic!("이미지 블록이어야 한다: {other:?}"),
        }
        assert!(ReadTool::default().execute("t", json!({"path": "i.png", "truncation": "head"}), ToolContext::new(d.path())).await.is_ok(), "head는 받는다");
        let e = ReadTool::default().execute("t", json!({"path": "i.png", "truncation": "last"}), ToolContext::new(d.path())).await.unwrap_err();
        assert_eq!(e.0, "Explicit truncation for image reads is not yet supported.");
    }

    #[tokio::test]
    async fn hashline_bare_read_matches_original_capture() {
        let d = tempfile::tempdir().unwrap();
        parity_file(d.path());
        let out = read_hl(d.path(), json!({"path": "data.txt"})).await.unwrap();
        assert!(out.starts_with("252gz|line 252 한글\n253vu|line 253 한글\n254dz|line 254 한글\n"), "{out}");
        assert!(out.contains("\n300sr|line 300 한글\n301yy|\n\n[Showing last 50 of 301 lines (lines 252-301, ~1 KiB); omitted lines 1-251; re-read data.txt:1-301 or data.txt:raw for the full file]"), "{out}");
        assert!(out.ends_with("data.txt:raw for the full file]"), "{out}");
    }

    #[tokio::test]
    async fn hashline_range_read_matches_original_capture() {
        let d = tempfile::tempdir().unwrap();
        parity_file(d.path());
        let out = read_hl(d.path(), json!({"path": "data.txt:5-7"})).await.unwrap();
        assert_eq!(
            out,
            "4as|line 4 한글\n5fr|line 5 한글\n6bm|line 6 한글\n7fx|line 7 한글\n8he|line 8 한글\n9yw|line 9 한글\n10dh|line 10 한글\n\n[Showing lines 4-10 of 301. Use :11 to continue]"
        );
    }

    #[tokio::test]
    async fn hashline_is_off_for_raw_and_oversized_line_gets_warning() {
        let d = tempfile::tempdir().unwrap();
        parity_file(d.path());
        // 원본 실측(`parity/out/tool-details/orig`의 `data.txt:raw:5-6`): 4번째 줄부터 끝까지, 앵커 없이.
        let want: String = (4..=300).map(|i| format!("line {i} 한글\n")).collect();
        assert_eq!(read_hl(d.path(), json!({"path": "data.txt:raw:5-6"})).await.unwrap(), want);
        std::fs::write(d.path().join("one.txt"), "가".repeat(20_000)).unwrap();
        let out = read_hl(d.path(), json!({"path": "one.txt"})).await.unwrap();
        assert_eq!(out, "[Line 1 is 58.6KB, exceeds 10.0KB limit. Hashline output requires full lines; cannot compute hashes for a truncated preview. Re-read one.txt:1-1 or one.txt:raw for the full file]");
    }

    #[tokio::test]
    async fn 글이_아닌_바이트는_대체_문자로_읽는다() {
        // 원본은 로컬 파일이 바이너리인지 따지지 않고 UTF-8로 풀어 읽는다. 제어 문자는 에이전트 루프가 지운다.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("b.bin"), [b'a', 0xff, b'b']).unwrap();
        assert_eq!(read(d.path(), "b.bin").await.unwrap(), "a\u{fffd}b");
    }

    #[tokio::test]
    async fn details는_원본과_같은_키를_낸다() {
        // 원본 실측(`parity/out/tool-details/orig/results.json`)의 `small.txt`, `small.txt:2`, `data.txt:5-7`.
        let d = tempfile::tempdir().unwrap();
        parity_file(d.path());
        std::fs::write(d.path().join("small.txt"), "하나\n둘\n셋").unwrap();
        let abs = |name: &str| d.path().join(name).to_string_lossy().into_owned();
        assert_eq!(
            details_of(d.path(), json!({"path": "small.txt"})).await,
            json!({"resolvedPath": abs("small.txt"), "displayContent": {"text": "하나\n둘\n셋", "startLine": 1}, "spillEligible": false, "meta": {"source": {"type": "path", "value": abs("small.txt")}}})
        );
        assert_eq!(
            details_of(d.path(), json!({"path": "small.txt:2"})).await,
            json!({"spillEligible": true, "displayContent": {"text": "하나\n둘\n셋", "startLine": 1}, "meta": {"source": {"type": "path", "value": abs("small.txt")}}})
        );
        let ranged = details_of(d.path(), json!({"path": "data.txt:5-7"})).await;
        assert_eq!(
            ranged["meta"]["truncation"],
            json!({"direction": "head", "truncatedBy": "lines", "totalLines": 301, "totalBytes": 98, "outputLines": 7, "outputBytes": 98, "shownRange": {"start": 4, "end": 10}, "nextOffset": 11})
        );
        assert_eq!(ranged["truncation"]["totalLines"], 298, "옛 절단 정보는 고른 구간(시작 줄부터 끝까지) 기준이다");
        assert_eq!(ranged["displayContent"]["startLine"], 4);
    }

    #[tokio::test]
    async fn edit_모드가_표시와_설명을_정한다() {
        use crate::edit_mode::{EditModeContext, EditSettings};
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f.txt"), "a\nb\n").unwrap();
        let ctx = EditModeContext::new(EditSettings { read_line_numbers: false, ..EditSettings::default() }, Some("openai/gpt-5.4".into()));
        let tool = ReadTool { ctx: Some(ctx.clone()), ..ReadTool::default() };
        // apply_patch 모드: 앵커도 줄 번호도 없다.
        let text = read_with(&tool, d.path(), json!({"path": "f.txt:1-2"})).await.unwrap();
        assert!(text.starts_with("a\nb"), "{text}");
        assert!(!tool.description().contains("`line+hash` anchors") && !tool.description().contains("line numbers: `41|"));
        // hashline 모드(모델이 바뀐 뒤): 앵커 접두와 앵커 설명 줄.
        ctx.set_model(Some("zai/glm-4.6".into()));
        let text = read_with(&tool, d.path(), json!({"path": "f.txt:1-2"})).await.unwrap();
        assert!(text.starts_with(&format!("1{}|a", crate::hashline::compute_line_hash("a"))), "{text}");
        assert!(tool.description().contains("`line+hash` anchors"));
        // readLineNumbers만 켠 replace 모드: 줄 번호 접두와 줄 번호 설명 줄.
        let ctx = EditModeContext::new(EditSettings { read_line_numbers: true, mode: Some("replace".into()), ..EditSettings::default() }, None);
        let tool = ReadTool { ctx: Some(ctx), ..ReadTool::default() };
        let text = read_with(&tool, d.path(), json!({"path": "f.txt:1-2"})).await.unwrap();
        assert!(text.starts_with("1|a\n2|b"), "{text}");
        assert!(tool.description().contains("prefixed with line numbers: `41|def alpha():`."));
    }

    /// 요약 시험용 TypeScript 소스(본문 4줄 이상인 함수 둘).
    const SUMMARY_TS: &str = "export function a(x: number): number {\n  const y = x + 1;\n  const z = y * 2;\n  return z;\n}\n\nexport function b() {\n  return 1;\n}\n\nexport class C {\n  m() {\n    one();\n    two();\n    three();\n  }\n  n() { return 1; }\n}\n";

    #[tokio::test]
    async fn 코드_파일은_선택자_없이_읽으면_구조_요약으로_나온다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("s.ts"), SUMMARY_TS).unwrap();
        let text = read(d.path(), "s.ts").await.unwrap();
        // 짝 괄호는 `.. ` 한 줄로 합쳐지고, 한 줄짜리 빈 구간 둘레(`export function b`)는 그대로 남는다.
        assert_eq!(
            text,
            "export function a(x: number): number { .. }\n\nexport function b() {\n  return 1;\n}\n\nexport class C { .. }\n\n[9 lines across 2 elided regions; read s.ts:raw or a line range like s.ts:1-9999 for verbatim content]"
        );
        let details = details_of(d.path(), json!({"path": "s.ts"})).await;
        assert_eq!(details["summary"], json!({"lines": 7, "elidedSpans": 2, "elidedLines": 9}));
        assert_eq!(details["spillEligible"], false);
        assert_eq!(details["displayContent"]["startLine"], 1);
    }

    #[tokio::test]
    async fn 요약은_hashline_앵커를_붙이고_접힌_줄은_구간_앵커로_낸다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("s.ts"), SUMMARY_TS).unwrap();
        let text = read_hl(d.path(), json!({"path": "s.ts"})).await.unwrap();
        let first = format!("1{}-5{}|export function a(x: number): number {{ .. }}", crate::hashline::compute_line_hash("export function a(x: number): number {"), crate::hashline::compute_line_hash("}"));
        assert!(text.starts_with(&first), "{text}");
    }

    #[tokio::test]
    async fn 선택자_raw_짧은_파일_문법_오류는_요약하지_않는다() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("s.ts"), SUMMARY_TS).unwrap();
        std::fs::write(d.path().join("small.ts"), "function f() {\n  return 1;\n}\n").unwrap();
        std::fs::write(d.path().join("bad.ts"), "export function broken( {\n  1;\n  2;\n  3;\n}\n").unwrap();
        std::fs::write(d.path().join("n.md"), "# t\n\n```ts\na\nb\nc\nd\n```\n").unwrap();
        for sel in ["s.ts:raw", "s.ts:1-3"] {
            let text = read(d.path(), sel).await.unwrap();
            assert!(!text.contains("elided region") && text.contains("const y = x + 1;"), "{sel}: {text}");
        }
        assert_eq!(read(d.path(), "small.ts").await.unwrap(), "function f() {\n  return 1;\n}\n");
        assert!(read(d.path(), "bad.ts").await.unwrap().contains("  1;\n  2;"));
        assert!(!read(d.path(), "n.md").await.unwrap().contains("elided region"), "산문 확장자는 요약하지 않는다");
    }

    #[tokio::test]
    async fn 요약_설정으로_끄거나_문턱과_산문을_바꾼다() {
        use crate::edit_mode::{EditModeContext, EditSettings, ReadSummarySettings};
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("s.ts"), SUMMARY_TS).unwrap();
        std::fs::write(d.path().join("n.md"), "# t\n\n```ts\na\nb\nc\nd\n```\n").unwrap();
        let with = |summary: ReadSummarySettings| ReadTool { ctx: Some(EditModeContext::new(EditSettings { read_summary: summary, read_line_numbers: false, ..EditSettings::default() }, None)), ..ReadTool::default() };
        let off = with(ReadSummarySettings { enabled: false, ..ReadSummarySettings::default() });
        assert!(!read_with(&off, d.path(), json!({"path": "s.ts"})).await.unwrap().contains("elided region"));
        let prose = with(ReadSummarySettings { prose: true, ..ReadSummarySettings::default() });
        assert!(read_with(&prose, d.path(), json!({"path": "n.md"})).await.unwrap().contains("elided region"));
        // 문턱을 3으로 낮추면 `b`의 본문(3줄 블록)도 접힌다.
        let low = with(ReadSummarySettings { min_body_lines: 3, ..ReadSummarySettings::default() });
        let text = read_with(&low, d.path(), json!({"path": "s.ts"})).await.unwrap();
        assert!(text.contains("export function b() { .. }"), "{text}");
    }

    #[tokio::test]
    async fn 요약이_바이트_상한을_넘으면_가장자리_창만_남기고_안내를_붙인다() {
        let d = tempfile::tempdir().unwrap();
        let src: String = (1..=1200).map(|i| format!("export function handler{i}(request: Request, response: Response): Promise<void> {{\n  const a = {i};\n  const b = a + 1;\n  return Promise.resolve(b);\n}}\n")).collect::<Vec<_>>().join("\n");
        std::fs::write(d.path().join("big.ts"), src).unwrap();
        for (direction, tail_note) in [(None, ""), (Some("last"), "; truncation: last"), (Some("both"), "; truncation: both")] {
            let args = match direction {
                Some(dir) => json!({"path": "big.ts", "truncation": dir}),
                None => json!({"path": "big.ts"}),
            };
            let text = read_with(&plain(), d.path(), args).await.unwrap();
            assert!(text.contains("[\u{2026} source lines ") && text.contains(" omitted \u{2026}]"), "{text}");
            assert!(text.contains(&format!("[Summary truncated at 20 KiB{tail_note}; re-read big.ts:1-7199 or big.ts:raw for the full source]")), "{text}");
            assert!(text.contains("elided region"));
        }
    }
}

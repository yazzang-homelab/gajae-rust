//! 도구 결과의 출력 메타(`details.meta`)와 결과 마무리. 원본 `tools/output-meta.ts`·`tools/tool-result.ts`를 옮겼다.
//!
//! 마무리 순서(원본 `wrappedExecute`, `output-meta.ts:1294`):
//! 1. 큰 결과를 산출물로 내보내고 머리·꼬리만 남긴다([`spill_large_result`]).
//! 2. 그래도 본문이 상한을 넘으면 한 번 더 줄인다([`enforce_inline_backstop`]).
//! 3. 메타에서 만든 안내(`[Showing lines …]` 등)를 본문 끝에 붙인다([`append_output_notice`]).
//!
//! 도구가 던진 오류(`Err(ToolError)`)에는 걸리지 않는다. 원본도 정상 반환에만 건다.
//!
//! # 미구현
//! - 설정 해석. `tools.artifactSpillThreshold`·`tools.readArtifactSpillThreshold`·`tools.artifactTailBytes`·
//!   `tools.artifactTailLines`·`tools.artifactHeadBytes`·`tools.maxInlineResultBytes`는 원본 기본값([`SpillConfig::default`])으로 고정이다.
//! - `secrets.enabled`일 때의 출력 가리기.
//! - LSP 진단 안내의 파일별 묶음(`formatGroupedDiagnosticMessages`). 진단을 채우는 도구가 없어 메시지를 한 줄씩 쓴다.
//! - 세션이 저장되지 않을 때 임시 디렉터리에 산출물을 두는 것(원본 `#ensureEphemeralArtifactManager`).
//!   산출물 디렉터리가 없으면 내보내지 않고 결과를 그대로 둔다.

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult, UserContentBlock};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::artifact;
use crate::sink::OutputSummary;
use crate::trunc::{By, MiddleBudget, ReadWindow, TruncationResult, WindowKind, count_lines, format_middle_elision_marker, group_thousands, truncate_middle, truncate_tail};
use crate::truncate::format_bytes;

/// 원본 `TruncationMeta["direction"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Head,
    Tail,
    Middle,
}

/// 줄 범위(1부터, 양 끝 포함).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSpan {
    pub start: i64,
    pub end: i64,
}

impl LineSpan {
    fn of(start: usize, end: usize) -> Self {
        Self { start: to_i64(start), end: to_i64(end) }
    }
}

fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// 원본 `TruncationMeta["partialLine"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialLine {
    pub line: usize,
    pub bytes: usize,
    pub source_bytes: usize,
}

/// 원본 `TruncationMeta`. 없는 값은 세션 파일에 쓰지 않는다.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncationMeta {
    pub direction: Direction,
    pub truncated_by: By,
    /// `"body"`면 도구가 본문에 직접 안내를 붙였다는 뜻이라 마무리 단계가 안내를 다시 붙이지 않는다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_owner: Option<String>,
    /// `"window"`면 범위가 고른 구간 기준이다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_base: Option<String>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_range: Option<LineSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_range: Option<LineSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail_range: Option<LineSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_line: Option<PartialLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elided_lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elided_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_truncated_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_failure_diagnostic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<i64>,
}

impl TruncationMeta {
    /// 필수 값만 채운 메타.
    pub fn new(direction: Direction, truncated_by: By, total_lines: usize, total_bytes: usize, output_lines: usize, output_bytes: usize) -> Self {
        Self {
            direction,
            truncated_by,
            notice_owner: None,
            range_base: None,
            total_lines,
            total_bytes,
            output_lines,
            output_bytes,
            max_bytes: None,
            shown_range: None,
            head_range: None,
            tail_range: None,
            partial_line: None,
            elided_lines: None,
            elided_bytes: None,
            artifact_id: None,
            artifact_truncated_bytes: None,
            artifact_failure_diagnostic: None,
            next_offset: None,
        }
    }

    fn owned_by_body(&self) -> bool {
        self.notice_owner.as_deref() == Some("body")
    }
}

/// 원본 `SourceMeta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMeta {
    #[serde(rename = "type")]
    pub kind: String,
    pub value: String,
}

/// 원본 `LimitsMeta`의 한 항목.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitHit {
    pub reached: usize,
    pub suggestion: usize,
}

/// 원본 `LimitsMeta["columnTruncated"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnTruncated {
    pub max_column: usize,
}

/// 원본 `LimitsMeta`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitsMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_limit: Option<LimitHit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_limit: Option<LimitHit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_limit: Option<LimitHit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_truncated: Option<ColumnTruncated>,
}

/// 원본 `DiagnosticMeta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticMeta {
    pub summary: String,
    pub messages: Vec<String>,
}

/// 원본 `OutputMeta`. `eviction`은 해석하지 않고 그대로 둔다.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<DiagnosticMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitsMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eviction: Option<Value>,
    /// 원본 `OutputMeta["retention"]` (#8037): `"bash"`면 결과 마무리 단계가 `tools.bashOutput*Bytes` 예산을 쓴다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<String>,
}

impl OutputMeta {
    fn is_empty(&self) -> bool {
        self.source.is_none() && self.truncation.is_none() && self.diagnostics.is_none() && self.limits.is_none() && self.eviction.is_none() && self.retention.is_none()
    }

    /// `details.meta`를 읽는다. 없거나 모양이 다르면 `None`.
    pub fn from_details(details: Option<&Value>) -> Option<Self> {
        serde_json::from_value(details?.get("meta")?.clone()).ok()
    }

    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// 원본 `OutputMetaBuilder.truncation`의 선택 인자.
#[derive(Debug, Clone, Default)]
pub struct TruncationOptions {
    /// 없으면 1.
    pub start_line: Option<usize>,
    pub total_file_lines: Option<usize>,
    pub artifact_id: Option<String>,
    pub max_bytes: Option<usize>,
    pub notice_owner_body: bool,
}

/// 원본 `OutputMetaBuilder.truncationWindows`의 선택 인자.
#[derive(Debug, Clone, Default)]
pub struct WindowOptions {
    pub artifact_id: Option<String>,
    pub notice_owner_body: bool,
    pub max_bytes: Option<usize>,
    /// `true`면 `rangeBase: "window"`.
    pub range_base_window: bool,
}

/// 원본 `ToolResultBuilder` + `OutputMetaBuilder`: `details`와 메타를 모아 결과를 만든다.
#[derive(Debug, Default)]
pub struct ResultBuilder {
    details: Map<String, Value>,
    meta: OutputMeta,
    content: Vec<UserContentBlock>,
    body_truncation_footer: Option<String>,
}

impl ResultBuilder {
    pub fn new(details: Map<String, Value>) -> Self {
        Self { details, ..Default::default() }
    }

    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.content = vec![UserContentBlock::text(text)];
        self
    }

    pub fn content(mut self, content: Vec<UserContentBlock>) -> Self {
        self.content = content;
        self
    }

    /// 본문 끝에 도구가 직접 붙인 절단 안내를 기억한다(원본 `rememberBodyTruncationFooter`).
    pub fn body_truncation_footer(mut self, footer: Option<String>) -> Self {
        self.body_truncation_footer = footer;
        self
    }

    pub fn source_path(mut self, value: impl Into<String>) -> Self {
        self.meta.source = Some(SourceMeta { kind: "path".into(), value: value.into() });
        self
    }

    /// 원본 `sourceUrl(value)`.
    pub fn source_url(mut self, value: impl Into<String>) -> Self {
        self.meta.source = Some(SourceMeta { kind: "url".into(), value: value.into() });
        self
    }

    /// 원본 `sourceInternal(value)`: 내부 주소(`rule://`·`skill://`…) 출처.
    pub fn source_internal(mut self, value: impl Into<String>) -> Self {
        self.meta.source = Some(SourceMeta { kind: "internal".into(), value: value.into() });
        self
    }

    /// 원본 `limits({ columnMax })`. 0 이하면 아무 일도 하지 않는다.
    pub fn column_truncated(mut self, max_column: usize) -> Self {
        if max_column > 0 {
            self.meta.limits.get_or_insert_with(LimitsMeta::default).column_truncated = Some(ColumnTruncated { max_column });
        }
        self
    }

    /// 원본 `resultLimit(reached)`: 제안값은 두 배.
    pub fn result_limit(mut self, reached: usize) -> Self {
        if reached > 0 {
            self.meta.limits.get_or_insert_with(LimitsMeta::default).result_limit = Some(LimitHit { reached, suggestion: reached * 2 });
        }
        self
    }

    /// 원본 `matchLimit(reached)`.
    pub fn match_limit(mut self, reached: usize) -> Self {
        if reached > 0 {
            self.meta.limits.get_or_insert_with(LimitsMeta::default).match_limit = Some(LimitHit { reached, suggestion: reached * 2 });
        }
        self
    }

    /// 메타를 직접 넣는다(bash처럼 출력 요약에서 만든 경우).
    pub fn truncation_meta(mut self, meta: Option<TruncationMeta>) -> Self {
        if meta.is_some() {
            self.meta.truncation = meta;
        }
        self
    }

    /// 원본 `truncationFromSummary(summary, { direction: "tail", noticeOwner })`(`output-meta.ts:348`).
    /// 잘리지 않았고 산출물 흔적도 없으면 아무 일도 하지 않는다. `body_owns_notice`면 `noticeOwner: "body"`로 적어
    /// 마무리 단계가 안내를 다시 붙이지 않게 한다.
    pub fn truncation_from_summary(mut self, summary: &OutputSummary, body_owns_notice: bool) -> Self {
        if let Some(meta) = truncation_meta_from_summary(summary, body_owns_notice) {
            self.meta.truncation = Some(meta);
        }
        self
    }

    /// 원본 `truncation(result, options)`. 잘리지 않았으면 아무 일도 하지 않는다.
    pub fn truncation(mut self, result: &TruncationResult, direction: Direction, options: &TruncationOptions) -> Self {
        if let Some(meta) = truncation_meta_from_result(result, direction, options) {
            self.meta.truncation = Some(meta);
        }
        self
    }

    /// 원본 `truncationWindows(windows, options)`.
    pub fn truncation_windows(mut self, window: &ReadWindow, options: &WindowOptions) -> Self {
        if let Some(meta) = truncation_meta_from_window(window, options) {
            self.meta.truncation = Some(meta);
        }
        self
    }

    /// 원본 `ToolResultBuilder.retention(policy)` (#8037): 결과 본문 보존 정책(`"bash"`)을 찍는다.
    pub fn retention(mut self, policy: impl Into<String>) -> Self {
        self.meta.retention = Some(policy.into());
        self
    }

    /// 원본 `done()`: 메타가 비어 있지 않으면 `details.meta`에 넣고, `details`가 비면 없앤다.
    pub fn done(mut self) -> ToolResult {
        if !self.meta.is_empty() {
            self.details.insert("meta".into(), self.meta.to_value());
        }
        ToolResult {
            content: self.content,
            details: (!self.details.is_empty()).then_some(Value::Object(self.details)),
            is_error: false,
            body_truncation_footer: self.body_truncation_footer,
        }
    }
}

/// 원본 `OutputMetaBuilder.truncationFromSummary(summary, { direction: "tail" })`(`output-meta.ts:348`)가 만드는 절단 메타.
/// 잘리지 않았고 산출물 흔적도 없으면 `None`. 가운데 생략(`elidedBytes`)이 있으면 `middle` 메타를 만든다.
pub fn truncation_meta_from_summary(summary: &OutputSummary, body_owns_notice: bool) -> Option<TruncationMeta> {
    let artifact_truncated_bytes = summary.artifact_truncated_bytes.filter(|n| *n > 0);
    let has_artifact_evidence = summary.artifact_id.is_some() || summary.artifact_failure_diagnostic.is_some() || artifact_truncated_bytes.is_some();
    if !summary.truncated && !has_artifact_evidence {
        return None;
    }
    let body_owns_artifact = summary.artifact_id.as_deref().is_some_and(|id| {
        summary.output.contains(&format!("artifact://{id}"))
            && (artifact_truncated_bytes.is_none() || summary.output.contains(&format_artifact_reference(id, artifact_truncated_bytes)))
    });
    let owner = body_owns_notice || body_owns_artifact;
    // 가운데 생략: 싱크가 머리와 꼬리를 남기고 표지를 넣었다.
    if let Some(elided_bytes) = summary.elided_bytes.filter(|n| *n > 0) {
        let elided_lines = summary.elided_lines.unwrap_or_else(|| summary.total_lines.saturating_sub(summary.output_lines));
        let kept_lines = summary.output_lines.saturating_sub(1); // 표지 줄 하나를 뺀다
        let head_lines = kept_lines.div_ceil(2);
        let tail_lines = kept_lines - head_lines;
        let mut meta = TruncationMeta::new(Direction::Middle, By::Middle, summary.total_lines, summary.total_bytes, summary.output_lines, summary.output_bytes);
        if owner {
            meta.notice_owner = Some("body".into());
        }
        meta.head_range = (head_lines > 0).then(|| LineSpan::of(1, head_lines));
        meta.tail_range = (tail_lines > 0).then(|| LineSpan { start: to_i64(summary.total_lines) - to_i64(tail_lines) + 1, end: to_i64(summary.total_lines) });
        meta.elided_bytes = Some(elided_bytes);
        meta.elided_lines = Some(elided_lines);
        meta.artifact_id = summary.artifact_id.clone();
        meta.artifact_truncated_bytes = artifact_truncated_bytes;
        meta.artifact_failure_diagnostic = summary.artifact_failure_diagnostic.clone();
        return Some(meta);
    }
    let truncated_by = if summary.output_bytes < summary.total_bytes {
        By::Bytes
    } else if summary.output_lines < summary.total_lines {
        By::Lines
    } else {
        By::Bytes
    };
    let mut meta = TruncationMeta::new(Direction::Tail, truncated_by, summary.total_lines, summary.total_bytes, summary.output_lines, summary.output_bytes);
    if owner {
        meta.notice_owner = Some("body".into());
    }
    let total = to_i64(summary.total_lines);
    meta.shown_range = Some(LineSpan { start: total - to_i64(summary.output_lines) + 1, end: total });
    meta.artifact_id = summary.artifact_id.clone();
    meta.artifact_truncated_bytes = artifact_truncated_bytes;
    meta.artifact_failure_diagnostic = summary.artifact_failure_diagnostic.clone();
    Some(meta)
}

/// 원본 `OutputMetaBuilder.truncation`.
pub fn truncation_meta_from_result(result: &TruncationResult, direction: Direction, options: &TruncationOptions) -> Option<TruncationMeta> {
    if !result.is_truncated() {
        return None;
    }
    let start_line = options.start_line.unwrap_or(1);
    let output_lines = result.output_lines.unwrap_or(result.total_lines);
    let output_bytes = result.output_bytes.unwrap_or(result.total_bytes);
    let is_middle = direction == Direction::Middle || result.truncated_by == Some(By::Middle);
    let effective_total_lines = options.total_file_lines.unwrap_or(result.total_lines);
    let owner = options.notice_owner_body.then(|| "body".to_string());

    if is_middle {
        let elided_lines = result.elided_lines.unwrap_or(effective_total_lines.saturating_sub(output_lines));
        let elided_bytes = result.elided_bytes.unwrap_or(result.total_bytes.saturating_sub(output_bytes));
        // 표시 줄 하나를 뺀 나머지를 머리·꼬리로 나눈다.
        let kept = output_lines.saturating_sub(1);
        let head_lines = kept.div_ceil(2);
        let tail_lines = kept - head_lines;
        let mut meta = TruncationMeta::new(Direction::Middle, By::Middle, effective_total_lines, result.total_bytes, output_lines, output_bytes);
        meta.notice_owner = owner;
        meta.max_bytes = options.max_bytes;
        meta.head_range = (head_lines > 0).then(|| LineSpan::of(1, head_lines));
        meta.tail_range = (tail_lines > 0).then(|| LineSpan { start: to_i64(effective_total_lines) - to_i64(tail_lines) + 1, end: to_i64(effective_total_lines) });
        meta.elided_lines = Some(elided_lines);
        meta.elided_bytes = Some(elided_bytes);
        meta.artifact_id = options.artifact_id.clone();
        return Some(meta);
    }

    let truncated_by = if result.truncated_by == Some(By::Lines) { By::Lines } else { By::Bytes };
    let (shown_start, shown_end) = if direction == Direction::Tail {
        (to_i64(result.total_lines) - to_i64(output_lines) + 1, to_i64(result.total_lines))
    } else {
        (to_i64(start_line), to_i64(start_line) + to_i64(output_lines) - 1)
    };
    let mut meta = TruncationMeta::new(direction, truncated_by, effective_total_lines, result.total_bytes, output_lines, output_bytes);
    meta.notice_owner = owner;
    meta.max_bytes = options.max_bytes;
    meta.shown_range = Some(LineSpan { start: shown_start, end: shown_end });
    meta.artifact_id = options.artifact_id.clone();
    meta.next_offset = (direction == Direction::Head).then_some(shown_end + 1);
    Some(meta)
}

/// 원본 `OutputMetaBuilder.truncationWindows`: 실제로 남긴 머리·꼬리 창에서 메타를 만든다.
pub fn truncation_meta_from_window(window: &ReadWindow, options: &WindowOptions) -> Option<TruncationMeta> {
    if window.kind == WindowKind::Full {
        return None;
    }
    let max_bytes = options.max_bytes.or(window.max_bytes);
    let owner = options.notice_owner_body.then(|| "body".to_string());
    let range_base = options.range_base_window.then(|| "window".to_string());
    let fallback_by = if window.truncated_by == Some(By::Bytes) { By::Bytes } else { By::Lines };
    let fill = |mut meta: TruncationMeta| {
        meta.notice_owner = owner.clone();
        meta.range_base = range_base.clone();
        meta.max_bytes = max_bytes;
        meta.artifact_id = options.artifact_id.clone();
        meta
    };

    if let Some(partial) = window.partial_tail() {
        let head_bytes = window.head.as_ref().map_or(0, |h| h.bytes);
        let separator_bytes = usize::from(window.head.is_some());
        let marker_bytes = if window.elided_lines > 0 { format_middle_elision_marker(window.elided_lines, window.elided_bytes).len() + 1 } else { 0 };
        let output_lines = window.output_lines_override.unwrap_or_else(|| match &window.head {
            Some(head) => head.lines + partial.lines + usize::from(window.elided_lines > 0),
            None => partial.lines,
        });
        let output_bytes = window.output_bytes_override.unwrap_or(head_bytes + partial.bytes + separator_bytes + marker_bytes);
        let direction = if window.kind == WindowKind::TailOnly { Direction::Tail } else { Direction::Middle };
        let mut meta = fill(TruncationMeta::new(direction, By::Bytes, window.total_lines, window.total_bytes, output_lines, output_bytes));
        meta.partial_line = Some(PartialLine { line: partial.start_line, bytes: partial.bytes, source_bytes: partial.source_line_bytes.unwrap_or(partial.bytes) });
        return Some(meta);
    }

    if window.kind == WindowKind::HeadOnly
        && let Some(head) = &window.head
    {
        let mut meta = fill(TruncationMeta::new(
            Direction::Head,
            fallback_by,
            window.total_lines,
            window.total_bytes,
            window.output_lines_override.unwrap_or(head.lines),
            window.output_bytes_override.unwrap_or(head.bytes),
        ));
        meta.shown_range = Some(LineSpan::of(head.start_line, head.end_line));
        meta.next_offset = Some(to_i64(head.end_line) + 1);
        return Some(meta);
    }

    if window.kind == WindowKind::TailOnly
        && let Some(tail) = &window.tail
    {
        let mut meta = fill(TruncationMeta::new(
            Direction::Tail,
            fallback_by,
            window.total_lines,
            window.total_bytes,
            window.output_lines_override.unwrap_or(tail.lines),
            window.output_bytes_override.unwrap_or(tail.bytes),
        ));
        meta.shown_range = Some(LineSpan::of(tail.start_line, tail.end_line));
        return Some(meta);
    }

    let (Some(head), Some(tail)) = (&window.head, &window.tail) else { return None };
    let marker = format_middle_elision_marker(window.elided_lines, window.elided_bytes);
    let mut meta =
        fill(TruncationMeta::new(Direction::Middle, By::Middle, window.total_lines, window.total_bytes, head.lines + tail.lines + 1, head.bytes + tail.bytes + marker.len() + 2));
    meta.head_range = Some(LineSpan::of(head.start_line, head.end_line));
    meta.tail_range = Some(LineSpan::of(tail.start_line, tail.end_line));
    meta.elided_lines = Some(window.elided_lines);
    meta.elided_bytes = Some(window.elided_bytes);
    Some(meta)
}

// ─── 안내문 ──────────────────────────────────────────────────────────────

/// 원본 `formatFullOutputReference`.
pub fn format_full_output_reference(artifact_id: &str) -> String {
    format!("Read artifact://{artifact_id} for full output")
}

/// 원본 `formatArtifactReference`: 산출물이 저장 한도에서 잘렸으면 전체라고 말하지 않는다.
pub fn format_artifact_reference(artifact_id: &str, artifact_truncated_bytes: Option<usize>) -> String {
    match artifact_truncated_bytes {
        Some(n) if n > 0 => format!("Read artifact://{artifact_id} for retained output (at least {} omitted by the artifact storage cap)", format_bytes(n)),
        _ => format_full_output_reference(artifact_id),
    }
}

fn artifact_notice(t: &TruncationMeta) -> String {
    let reference = t.artifact_id.as_deref().map(|id| format_artifact_reference(id, t.artifact_truncated_bytes));
    if let Some(diagnostic) = &t.artifact_failure_diagnostic {
        let failure = format!("Artifact storage failed: {diagnostic}");
        return match reference {
            Some(r) => format!("{r}; {failure}"),
            None => failure,
        };
    }
    reference.unwrap_or_else(|| format!("Artifact storage omitted at least {}; no artifact reference is available", format_bytes(t.artifact_truncated_bytes.unwrap_or(0))))
}

fn has_artifact_notice(t: &TruncationMeta) -> bool {
    t.artifact_id.is_some() || t.artifact_truncated_bytes.unwrap_or(0) > 0 || t.artifact_failure_diagnostic.is_some()
}

/// 원본 `formatTruncationMetaNotice`.
pub fn format_truncation_meta_notice(t: &TruncationMeta) -> String {
    let window_base = t.range_base.as_deref() == Some("window");
    let range_total = if window_base { format!("the selected {}-line range", t.total_lines) } else { t.total_lines.to_string() };
    let lines_word = if window_base { "" } else { " lines" };
    let with_artifact = |mut notice: String| {
        if has_artifact_notice(t) {
            notice.push_str(". ");
            notice.push_str(&artifact_notice(t));
        }
        notice
    };

    if let Some(p) = &t.partial_line {
        let mut notice = format!("Showing last {} of line {} of {range_total}", format_bytes(p.bytes), p.line);
        if p.source_bytes > p.bytes {
            notice.push_str(&format!(" (line is {})", format_bytes(p.source_bytes)));
        }
        return with_artifact(notice);
    }

    if t.direction == Direction::Middle {
        let elided_bytes = t.elided_bytes.unwrap_or(t.total_bytes.saturating_sub(t.output_bytes));
        let elided_lines = t.elided_lines.unwrap_or(t.total_lines.saturating_sub(t.output_lines));
        let mut notice = match (&t.head_range, &t.tail_range) {
            (Some(h), Some(tl)) if elided_lines == 0 && h == tl => {
                format!("Showing head and tail of line {} of {range_total}; {} middle bytes elided", h.start, format_bytes(elided_bytes))
            }
            (Some(h), Some(tl)) => format!(
                "Showing lines {}-{} and {}-{} of {range_total}; {} middle line{} ({}) elided",
                h.start,
                h.end,
                tl.start,
                tl.end,
                group_thousands(elided_lines),
                if elided_lines == 1 { "" } else { "s" },
                format_bytes(elided_bytes)
            ),
            _ => format!("Showing {} of {range_total}{lines_word}; {} middle bytes elided", t.output_lines, format_bytes(elided_bytes)),
        };
        if let Some(next) = t.next_offset {
            notice.push_str(&format!(". Use :{next} to continue"));
        }
        return with_artifact(notice);
    }

    let mut notice = match &t.shown_range {
        Some(r) if r.end >= r.start => format!("Showing lines {}-{} of {range_total}", r.start, r.end),
        _ => format!("Showing {} of {range_total}{lines_word}", t.output_lines),
    };
    if t.truncated_by == By::Bytes {
        notice.push_str(&format!(" ({} limit)", format_bytes(t.max_bytes.unwrap_or(t.output_bytes))));
    }
    if let Some(next) = t.next_offset {
        notice.push_str(&format!(". Use :{next} to continue"));
    }
    with_artifact(notice)
}

/// 원본 `formatOutputNotice`: 모델에게 보이는 안내. 없으면 빈 글.
pub fn format_output_notice(meta: &OutputMeta) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = &meta.truncation
        && !t.owned_by_body()
    {
        parts.push(format_truncation_meta_notice(t));
    }
    if let Some(limits) = &meta.limits {
        if let Some(l) = limits.match_limit {
            parts.push(format!("{} matches limit reached. Use limit={} for more", l.reached, l.suggestion));
        }
        if let Some(l) = limits.result_limit {
            parts.push(format!("{} results limit reached. Use limit={} for more", l.reached, l.suggestion));
        }
        if let Some(l) = limits.head_limit {
            parts.push(format!("{} results limit reached. Use limit={} for more", l.reached, l.suggestion));
        }
        if let Some(c) = limits.column_truncated {
            parts.push(format!("Some lines truncated to {} chars", c.max_column));
        }
    }
    let mut notice = if parts.is_empty() { String::new() } else { format!("\n\n[{}]", parts.join(". ")) };
    if let Some(d) = &meta.diagnostics
        && !d.messages.is_empty()
    {
        // 원본 `formatGroupedDiagnosticMessages`: 파일별로 묶어 쓴다.
        notice.push_str(&format!("\n\nLSP Diagnostics ({}):\n{}", d.summary, crate::lsp::utils::format_grouped_diagnostic_messages(&d.messages)));
    }
    notice
}

/// 원본 `appendOutputNotice`: 마지막 글 블록 끝에 붙인다. 글 블록이 없으면 새로 만든다.
pub fn append_output_notice(mut content: Vec<UserContentBlock>, meta: &OutputMeta) -> Vec<UserContentBlock> {
    let notice = format_output_notice(meta);
    if notice.is_empty() {
        return content;
    }
    for block in content.iter_mut().rev() {
        if let UserContentBlock::Text(t) = block {
            t.text.push_str(&notice);
            return content;
        }
    }
    content.push(UserContentBlock::text(notice.trim()));
    content
}

// ─── 신뢰할 수 없는 내용 울타리 ─────────────────────────────────────────

const UNTRUSTED_FENCE_OPEN: &str = "<untrusted-content>\n";
const UNTRUSTED_FENCE_CLOSE: &str = "\n</untrusted-content>";

fn has_outer_untrusted_fence(text: &str) -> bool {
    text.starts_with(UNTRUSTED_FENCE_OPEN) && text.ends_with(UNTRUSTED_FENCE_CLOSE) && text.len() > UNTRUSTED_FENCE_OPEN.len() + UNTRUSTED_FENCE_CLOSE.len()
}

/// 원본 `hideFenceCloser`: 본문 안의 닫는 태그(대소문자 무관)를 무력화한다.
fn hide_fence_closer(value: &str) -> String {
    const CLOSER: &str = "</untrusted-content>";
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut at = 0usize;
    while let Some(found) = lower.get(at..).and_then(|rest| rest.find(CLOSER)) {
        let start = at + found;
        out.push_str(value.get(at..start).unwrap_or(""));
        out.push_str("&lt;");
        out.push_str(value.get(start + 1..start + CLOSER.len()).unwrap_or(""));
        at = start + CLOSER.len();
    }
    out.push_str(value.get(at..).unwrap_or(""));
    out
}

struct SplitFence {
    body_start: usize,
    body_end: usize,
    close_end: usize,
}

/// 원본 `splitFenceAt`: 꼬리 자르기가 여는 태그를 떼어 낸 울타리를 찾는다.
fn split_fence_at(text: &str, cut: usize) -> Option<SplitFence> {
    let mut search = 0usize;
    while search <= cut && search < text.len() {
        let open_start = search + text.get(search..)?.find(UNTRUSTED_FENCE_OPEN)?;
        if open_start >= cut {
            return None;
        }
        let body_start = open_start + UNTRUSTED_FENCE_OPEN.len();
        let body_end = body_start + text.get(body_start..)?.find(UNTRUSTED_FENCE_CLOSE)?;
        let close_end = body_end + UNTRUSTED_FENCE_CLOSE.len();
        if cut < close_end {
            return Some(SplitFence { body_start, body_end, close_end });
        }
        search = close_end;
    }
    None
}

/// 원본 `repairSplitFenceTail`: 줄·바이트 예산이 모두 남으면 여는 태그를 되돌려 놓는다.
fn repair_split_fence_tail(full: &str, truncated: TruncationResult, max_lines: usize, max_bytes: usize) -> TruncationResult {
    if !truncated.is_truncated() || !full.ends_with(&truncated.content) {
        return truncated;
    }
    let cut = full.len() - truncated.content.len();
    let Some(split) = split_fence_at(full, cut) else { return truncated };
    let retained = if cut < split.body_end { full.get(cut.max(split.body_start)..split.body_end).unwrap_or("") } else { "" };
    let suffix = full.get(cut.max(split.close_end)..).unwrap_or("");
    let escaped = hide_fence_closer(retained);
    if escaped.is_empty() {
        return truncated;
    }
    let shell_lines = count_lines(&format!("{UNTRUSTED_FENCE_OPEN}.{UNTRUSTED_FENCE_CLOSE}{suffix}")) - 1;
    let tag_bytes = UNTRUSTED_FENCE_OPEN.len() + UNTRUSTED_FENCE_CLOSE.len();
    let (Some(mut body_lines), Some(inner_bytes)) = (max_lines.checked_sub(shell_lines), max_bytes.checked_sub(tag_bytes + suffix.len())) else {
        return truncated;
    };
    if inner_bytes < 1 {
        return truncated;
    }
    let mut fitted: Option<String> = None;
    while body_lines >= 1 {
        let body = truncate_tail(&escaped, body_lines, inner_bytes).content;
        if body.is_empty() {
            break;
        }
        let content = format!("{UNTRUSTED_FENCE_OPEN}{body}{UNTRUSTED_FENCE_CLOSE}{suffix}");
        let lines = count_lines(&content);
        if lines <= max_lines {
            if content.len() <= max_bytes {
                fitted = Some(content);
            }
            break;
        }
        body_lines = body_lines.saturating_sub(lines - max_lines);
    }
    let Some(fitted) = fitted else { return truncated };
    TruncationResult { truncated: Some(true), output_lines: Some(count_lines(&fitted)), output_bytes: Some(fitted.len()), content: fitted, ..truncated }
}

/// 원본 `truncateTailKeepingUntrustedFence`: 꼬리만 남기면 바깥 울타리의 여는 태그가 떨어지므로 다시 감싼다.
pub fn truncate_tail_keeping_untrusted_fence(full: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let truncated = truncate_tail(full, max_lines, max_bytes);
    if !has_outer_untrusted_fence(full) {
        return repair_split_fence_tail(full, truncated, max_lines, max_bytes);
    }
    if truncated.content.starts_with(UNTRUSTED_FENCE_OPEN) && truncated.content.ends_with(UNTRUSTED_FENCE_CLOSE) {
        return truncated;
    }
    let overhead = UNTRUSTED_FENCE_OPEN.len() + UNTRUSTED_FENCE_CLOSE.len();
    let body = full.get(UNTRUSTED_FENCE_OPEN.len()..full.len() - UNTRUSTED_FENCE_CLOSE.len()).unwrap_or("");
    let inner_budget = max_bytes.saturating_sub(overhead);
    let inner = truncate_tail(body, max_lines, inner_budget);
    let mut escaped = hide_fence_closer(&inner.content);
    let mut content = format!("{UNTRUSTED_FENCE_OPEN}{escaped}{UNTRUSTED_FENCE_CLOSE}");
    if content.len() > max_bytes {
        escaped = hide_fence_closer(&truncate_tail(&escaped, max_lines, inner_budget).content);
        content = format!("{UNTRUSTED_FENCE_OPEN}{escaped}{UNTRUSTED_FENCE_CLOSE}");
    }
    if content.len() > max_bytes {
        return truncated;
    }
    TruncationResult {
        truncated: Some(true),
        truncated_by: inner.truncated_by.or(truncated.truncated_by),
        output_lines: Some(count_lines(&content)),
        output_bytes: Some(content.len()),
        content,
        ..truncated
    }
}

// ─── 큰 결과 내보내기 ───────────────────────────────────────────────────

/// 원본 `getSpillConfig`가 읽는 설정. 단위는 바이트·줄.
#[derive(Debug, Clone, Copy)]
pub struct SpillConfig {
    /// `tools.artifactSpillThreshold`(50 KiB).
    pub threshold: usize,
    /// `tools.readArtifactSpillThreshold`(256 KiB). read 도구에만 쓴다.
    pub read_threshold: usize,
    /// `tools.artifactTailBytes`(20 KiB).
    pub tail_bytes: usize,
    /// `tools.artifactTailLines`(500).
    pub tail_lines: usize,
    /// `tools.artifactHeadBytes`(20 KiB). 0이면 꼬리만 남긴다.
    pub head_bytes: usize,
    /// `tools.bashOutputTailBytes`(1 KiB, #8037). `meta.retention == "bash"` 결과에만 쓴다.
    pub bash_tail_bytes: usize,
    /// `tools.bashOutputHeadBytes`(0 KiB, #8037). `meta.retention == "bash"` 결과에만 쓴다.
    pub bash_head_bytes: usize,
    /// `tools.maxInlineResultBytes`(12 KiB). 0이면 상한을 걸지 않는다.
    pub max_inline_bytes: usize,
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self {
            threshold: 50 * 1024,
            read_threshold: 256 * 1024,
            tail_bytes: 20 * 1024,
            tail_lines: 500,
            head_bytes: 20 * 1024,
            bash_tail_bytes: 1024,
            bash_head_bytes: 0,
            max_inline_bytes: 12 * 1024,
        }
    }
}

/// 원본 `resolveInlineExcerptBudgets` (#8037): 결과의 `meta.retention` 정책에 맞는 `(head_bytes, tail_bytes)`를 돌려준다.
fn resolve_inline_excerpt_budgets(existing: Option<&OutputMeta>, cfg: &SpillConfig) -> (usize, usize) {
    if existing.and_then(|m| m.retention.as_deref()) == Some("bash") {
        return (cfg.bash_head_bytes, cfg.bash_tail_bytes);
    }
    (cfg.head_bytes, cfg.tail_bytes)
}

/// 비어 있지 않은 글 블록을 `\n`으로 이은 것. 글 블록이 없으면 `None`.
fn joined_text(content: &[UserContentBlock]) -> Option<String> {
    let parts: Vec<&str> = content.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { (!t.text.is_empty()).then_some(t.text.as_str()) } else { None }).collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// 첫 글 블록을 `text`로 바꾸고 나머지 글 블록은 버린다. 글이 아닌 블록은 제자리에 둔다.
fn replace_text(content: Vec<UserContentBlock>, text: String) -> Vec<UserContentBlock> {
    let mut out = Vec::with_capacity(content.len());
    let mut pending = Some(text);
    for block in content {
        match block {
            UserContentBlock::Text(_) => {
                if let Some(t) = pending.take() {
                    out.push(UserContentBlock::text(t));
                }
            }
            other => out.push(other),
        }
    }
    if let Some(t) = pending {
        out.push(UserContentBlock::text(t));
    }
    out
}

fn with_truncation(details: Option<Value>, existing: Option<OutputMeta>, truncation: TruncationMeta) -> Option<Value> {
    let mut meta = existing.unwrap_or_default();
    meta.truncation = Some(truncation);
    let mut map = match details {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    map.insert("meta".into(), meta.to_value());
    Some(Value::Object(map))
}

/// 원본 `spillLargeResultToArtifact`: 글이 문턱을 넘으면 전체를 산출물로 저장하고 머리·꼬리(가운데 생략)만 남긴다.
pub fn spill_large_result(mut result: ToolResult, tool_name: &str, artifacts_dir: Option<&Path>, cfg: &SpillConfig) -> ToolResult {
    if tool_name == "read" && result.details.as_ref().and_then(|d| d.get("spillEligible")).and_then(Value::as_bool) != Some(true) {
        return result;
    }
    let Some(dir) = artifacts_dir else { return result };
    let threshold = if tool_name == "read" { cfg.read_threshold } else { cfg.threshold };
    if threshold == 0 {
        return result;
    }
    let existing = OutputMeta::from_details(result.details.as_ref());
    if existing.as_ref().and_then(|m| m.truncation.as_ref()).is_some_and(|t| t.artifact_id.is_some()) {
        return result;
    }
    let Some(full_text) = joined_text(&result.content) else { return result };
    if full_text.len() <= threshold {
        return result;
    }
    // 원본은 저장에 실패하면(`saveArtifact`가 id를 주지 않으면) 결과를 그대로 둔다.
    let Ok(artifact_id) = artifact::save(dir, &full_text, tool_name) else { return result };

    let (head_bytes, tail_bytes) = resolve_inline_excerpt_budgets(existing.as_ref(), cfg);
    let truncated = if head_bytes > 0 {
        truncate_middle(
            &full_text,
            MiddleBudget { max_bytes: head_bytes + tail_bytes, max_lines: cfg.tail_lines * 2, max_head_bytes: Some(head_bytes), max_head_lines: Some(cfg.tail_lines) },
        )
    } else {
        truncate_tail_keeping_untrusted_fence(&full_text, cfg.tail_lines, tail_bytes)
    };
    let output_lines = truncated.output_lines.unwrap_or(truncated.total_lines);
    let output_bytes = truncated.output_bytes.unwrap_or(truncated.total_bytes);
    let truncation = if truncated.truncated_by == Some(By::Middle) {
        let kept = output_lines.saturating_sub(1);
        let head_lines = kept.div_ceil(2);
        let tail_lines = kept - head_lines;
        let mut meta = TruncationMeta::new(Direction::Middle, By::Middle, truncated.total_lines, truncated.total_bytes, output_lines, output_bytes);
        meta.max_bytes = Some(head_bytes + tail_bytes);
        meta.head_range = (head_lines > 0).then(|| LineSpan::of(1, head_lines));
        meta.tail_range = (tail_lines > 0).then(|| LineSpan::of(truncated.total_lines - tail_lines + 1, truncated.total_lines));
        meta.elided_lines = Some(truncated.elided_lines.unwrap_or(truncated.total_lines.saturating_sub(output_lines)));
        meta.elided_bytes = Some(truncated.elided_bytes.unwrap_or(truncated.total_bytes.saturating_sub(output_bytes)));
        meta.artifact_id = Some(artifact_id);
        meta
    } else {
        let mut meta = TruncationMeta::new(Direction::Tail, truncated.truncated_by.unwrap_or(By::Bytes), truncated.total_lines, truncated.total_bytes, output_lines, output_bytes);
        meta.max_bytes = Some(tail_bytes);
        meta.shown_range = Some(LineSpan { start: to_i64(truncated.total_lines) - to_i64(output_lines) + 1, end: to_i64(truncated.total_lines) });
        meta.artifact_id = Some(artifact_id);
        meta
    };
    result.content = replace_text(result.content, truncated.content);
    result.details = with_truncation(result.details, existing, truncation);
    result
}

/// 원본 `stripBodyOwnedTruncationFooter`.
fn strip_body_owned_footer<'a>(text: &'a str, footer: Option<&str>) -> &'a str {
    let Some(footer) = footer.filter(|f| !f.is_empty()) else { return text };
    let trimmed = js_trim_end(text);
    match trimmed.strip_suffix(js_trim(footer)) {
        Some(rest) => js_trim_end(rest),
        None => text,
    }
}

/// JS `String.prototype.trimEnd`가 지우는 공백(유니코드 공백 + 줄 끝 문자 + BOM).
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_space)
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// 원본 `enforceInlineResultBackstop`: 내보내기 단계가 건너뛴 결과까지 포함해 본문 글을 상한 안으로 줄인다.
pub fn enforce_inline_backstop(mut result: ToolResult, tool_name: &str, artifacts_dir: Option<&Path>, cfg: &SpillConfig) -> ToolResult {
    const MARKER_RESERVE: usize = 256;
    if cfg.max_inline_bytes == 0 {
        return result;
    }
    let Some(rendered) = joined_text(&result.content) else { return result };
    let full_text = strip_body_owned_footer(&rendered, result.body_truncation_footer.as_deref());
    if full_text.len() <= cfg.max_inline_bytes {
        return result;
    }
    let existing = OutputMeta::from_details(result.details.as_ref());
    let prior = existing.as_ref().and_then(|m| m.truncation.clone());
    // 이미 산출물이 있으면 다시 쓰고, 없으면 전체를 저장한다. 저장할 곳이 없으면 줄이지 않는다(잃어버리는 것보다 낫다).
    let artifact_id = match prior.as_ref().and_then(|t| t.artifact_id.clone()) {
        Some(id) => id,
        None => match artifacts_dir.map(|dir| artifact::save(dir, full_text, tool_name)) {
            Some(Ok(id)) => id,
            _ => return result,
        },
    };

    let (head_bytes, tail_bytes) = resolve_inline_excerpt_budgets(existing.as_ref(), cfg);
    let budget = cfg.max_inline_bytes.saturating_sub(MARKER_RESERVE);
    let head_budget = head_bytes.min(budget / 2);
    let tail_budget = tail_bytes.min(budget.saturating_sub(head_budget));
    let tail_only_bytes = cfg.max_inline_bytes.min(tail_bytes);
    let mut truncated = if head_budget > 0 {
        truncate_middle(
            full_text,
            MiddleBudget { max_bytes: head_budget + tail_budget, max_lines: cfg.tail_lines * 2, max_head_bytes: Some(head_budget), max_head_lines: Some(cfg.tail_lines) },
        )
    } else {
        truncate_tail_keeping_untrusted_fence(full_text, cfg.tail_lines, tail_only_bytes)
    };
    if truncated.content.len() > cfg.max_inline_bytes {
        truncated = truncate_tail_keeping_untrusted_fence(full_text, cfg.tail_lines, tail_only_bytes);
    }

    let output_lines = truncated.output_lines.unwrap_or(truncated.total_lines);
    let output_bytes = truncated.output_bytes.unwrap_or(truncated.total_bytes);
    // 앞 단계의 메타가 있으면 그 전체 크기를 지킨다. 여기서 본 글은 이미 줄어든 것일 수 있다.
    let real_total_lines = prior.as_ref().map_or(truncated.total_lines, |t| t.total_lines);
    let real_total_bytes = prior.as_ref().map_or(truncated.total_bytes, |t| t.total_bytes);
    let next_offset = prior.as_ref().and_then(|t| t.next_offset);
    let mut meta = if truncated.truncated_by == Some(By::Middle) {
        let mut meta = TruncationMeta::new(Direction::Middle, By::Middle, real_total_lines, real_total_bytes, output_lines, output_bytes);
        meta.elided_lines = Some(real_total_lines.saturating_sub(output_lines));
        meta.elided_bytes = Some(real_total_bytes.saturating_sub(output_bytes));
        meta
    } else {
        let mut meta = TruncationMeta::new(Direction::Tail, truncated.truncated_by.unwrap_or(By::Bytes), real_total_lines, real_total_bytes, output_lines, output_bytes);
        meta.shown_range = Some(LineSpan { start: to_i64(real_total_lines) - to_i64(output_lines) + 1, end: to_i64(real_total_lines) });
        meta
    };
    meta.max_bytes = Some(cfg.max_inline_bytes);
    meta.artifact_id = Some(artifact_id);
    meta.next_offset = next_offset;

    result.content = replace_text(result.content, truncated.content);
    result.details = with_truncation(result.details, existing, meta);
    result
}

/// 마무리 세 단계를 차례로 건다.
pub fn finish_result(result: ToolResult, tool_name: &str, artifacts_dir: Option<&Path>, cfg: &SpillConfig) -> ToolResult {
    let result = spill_large_result(result, tool_name, artifacts_dir, cfg);
    let mut result = enforce_inline_backstop(result, tool_name, artifacts_dir, cfg);
    if let Some(meta) = OutputMeta::from_details(result.details.as_ref()) {
        result.content = append_output_notice(result.content, &meta);
    }
    result
}

/// 도구를 감싸 결과 마무리를 건다. 원본 `wrapToolWithMetaNotice`.
pub struct WithMetaNotice {
    inner: Arc<dyn AgentTool>,
    config: SpillConfig,
}

impl WithMetaNotice {
    pub fn wrap(inner: Arc<dyn AgentTool>) -> Arc<dyn AgentTool> {
        Arc::new(Self { inner, config: SpillConfig::default() })
    }

    pub fn wrap_with_config(inner: Arc<dyn AgentTool>, config: SpillConfig) -> Arc<dyn AgentTool> {
        Arc::new(Self { inner, config })
    }
}

impl AgentTool for WithMetaNotice {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    fn custom_wire_name(&self) -> Option<&str> {
        self.inner.custom_wire_name()
    }

    fn custom_format(&self) -> Option<Value> {
        self.inner.custom_format()
    }

    fn concurrency(&self) -> Concurrency {
        self.inner.concurrency()
    }

    fn intent(&self, args: &Value) -> Option<String> {
        self.inner.intent(args)
    }

    fn matcher_entries(&self, args: &Value, cwd: &std::path::Path) -> Option<Vec<gjc_core::MatcherEntry>> {
        self.inner.matcher_entries(args, cwd)
    }
    fn matcher_digest(&self, args: &Value, cwd: &std::path::Path) -> Option<String> {
        self.inner.matcher_digest(args, cwd)
    }
    fn raw_argument_validation(&self, args: &serde_json::Value) -> gjc_core::RawArgumentValidation {
        self.inner.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.inner.display_safe_escaped_arg_fields()
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let artifacts_dir = ctx.artifacts_dir.clone();
            let result = self.inner.execute(tool_call_id, args, ctx).await?;
            let name = self.inner.name().to_string();
            let config = self.config;
            tokio::task::spawn_blocking(move || finish_result(result, &name, artifacts_dir.as_deref(), &config)).await.map_err(crate::join_err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text_of(r: &ToolResult) -> String {
        r.joined_text()
    }

    #[test]
    fn 머리_절단_안내는_다음_시작_줄을_알려_준다() {
        let t = crate::trunc::truncate_head("1\n2\n3\n4", 2, 1000);
        let meta = truncation_meta_from_result(&t, Direction::Head, &TruncationOptions { start_line: Some(10), total_file_lines: Some(40), ..Default::default() }).unwrap();
        assert_eq!(format_truncation_meta_notice(&meta), "Showing lines 10-11 of 40. Use :12 to continue");
        assert_eq!(serde_json::to_value(&meta).unwrap(), json!({"direction": "head", "truncatedBy": "lines", "totalLines": 40, "totalBytes": 7, "outputLines": 2, "outputBytes": 3, "shownRange": {"start": 10, "end": 11}, "nextOffset": 12}));
    }

    #[test]
    fn 바이트로_잘리면_한도를_함께_적는다() {
        let mut meta = TruncationMeta::new(Direction::Tail, By::Bytes, 5001, 23893, 206, 1024);
        meta.shown_range = Some(LineSpan { start: 4796, end: 5001 });
        meta.artifact_id = Some("9".into());
        assert_eq!(format_truncation_meta_notice(&meta), "Showing lines 4796-5001 of 5001 (1.0KB limit). Read artifact://9 for full output");
    }

    #[test]
    fn 본문이_안내를_맡으면_다시_붙이지_않는다() {
        let mut meta = TruncationMeta::new(Direction::Tail, By::Lines, 301, 4692, 50, 784);
        meta.notice_owner = Some("body".into());
        let om = OutputMeta { truncation: Some(meta), ..Default::default() };
        assert_eq!(format_output_notice(&om), "");
    }

    #[test]
    fn 한도_안내는_한_대괄호에_마침표로_잇는다() {
        let r = ResultBuilder::new(Map::new()).text("a").result_limit(10).column_truncated(768).done();
        let r = finish_result(r, "find", None, &SpillConfig::default());
        assert_eq!(text_of(&r), "a\n\n[10 results limit reached. Use limit=20 for more. Some lines truncated to 768 chars]");
        assert_eq!(r.details.unwrap(), json!({"meta": {"limits": {"resultLimit": {"reached": 10, "suggestion": 20}, "columnTruncated": {"maxColumn": 768}}}}));
    }

    #[test]
    fn 큰_결과는_산출물로_가고_가운데가_빠진다() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=20_000).map(|i| format!("line {i}\n")).collect();
        let r = finish_result(ToolResult::text(body.clone()), "search", Some(dir.path()), &SpillConfig::default());
        let text = text_of(&r);
        assert!(text.starts_with("line 1\nline 2\n") && text.contains(" lines elided ("), "{}", text.get(..200).unwrap_or(""));
        assert!(text.ends_with("Read artifact://0 for full output]"), "{}", text.get(text.len() - 200..).unwrap_or(""));
        assert_eq!(std::fs::read_to_string(dir.path().join("0.search.log")).unwrap(), body, "산출물에는 전체가 있어야 한다");
        let meta = OutputMeta::from_details(r.details.as_ref()).unwrap().truncation.unwrap();
        // 줄 한도(머리 500 + 꼬리 500)가 먼저 걸려 12 KiB 상한까지 가지 않는다.
        assert_eq!((meta.total_lines, meta.total_bytes, meta.max_bytes, meta.artifact_id.as_deref()), (20_001, body.len(), Some(40 * 1024), Some("0")));
        assert_eq!((meta.head_range, meta.tail_range), (Some(LineSpan { start: 1, end: 500 }), Some(LineSpan { start: 19_502, end: 20_001 })));
    }

    #[test]
    fn 내보낸_뒤에도_상한을_넘으면_한_번_더_줄이고_산출물은_하나만_쓴다() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=2_000).map(|i| format!("{i} {}\n", "가".repeat(40))).collect();
        let r = finish_result(ToolResult::text(body.clone()), "search", Some(dir.path()), &SpillConfig::default());
        let text = text_of(&r);
        assert!(text.len() <= 12 * 1024 + 200, "본문은 상한 12 KiB(안내 제외) 안이어야 한다: {}", text.len());
        let meta = OutputMeta::from_details(r.details.as_ref()).unwrap().truncation.unwrap();
        assert_eq!((meta.total_lines, meta.total_bytes, meta.max_bytes, meta.artifact_id.as_deref()), (2_001, body.len(), Some(12 * 1024), Some("0")), "전체 크기는 처음 글 기준이어야 한다");
        // 번호 표식(`.artifact-id-N`)은 원본처럼 할당한 번호마다 남는다. 산출물 본문 파일만 센다.
        let logs = std::fs::read_dir(dir.path()).unwrap().flatten().filter(|e| !e.file_name().to_string_lossy().starts_with(".artifact-id-")).count();
        assert_eq!(logs, 1, "내보내기와 상한이 산출물을 따로 만들면 안 된다");
    }

    #[test]
    fn read는_내보낼_수_있다고_표시한_결과만_내보낸다() {
        let dir = tempfile::tempdir().unwrap();
        let body = "x".repeat(300 * 1024);
        let mut r = ToolResult::text(body.clone());
        r.details = Some(json!({"spillEligible": false}));
        let cfg = SpillConfig { max_inline_bytes: 0, ..Default::default() };
        let out = spill_large_result(r, "read", Some(dir.path()), &cfg);
        assert_eq!(text_of(&out).len(), body.len());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn 산출물_둘_곳이_없으면_줄이지_않는다() {
        let body = "y\n".repeat(20_000);
        let r = finish_result(ToolResult::text(body.clone()), "search", None, &SpillConfig::default());
        assert_eq!(text_of(&r), body);
        assert!(r.details.is_none());
    }

    #[test]
    fn 본문이_붙인_꼬리말은_상한을_잴_때_뺀다() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = SpillConfig { max_inline_bytes: 100, ..Default::default() };
        let footer = "[Showing last 3 of 9 lines]";
        let mut r = ToolResult::text(format!("{}\n\n{footer}", "z".repeat(90)));
        r.body_truncation_footer = Some(footer.to_string());
        let out = enforce_inline_backstop(r, "read", Some(dir.path()), &cfg);
        assert!(text_of(&out).ends_with(footer), "꼬리말을 뺀 본문은 상한 안이므로 그대로여야 한다");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn 꼬리만_남길_때_바깥_울타리를_다시_감싼다() {
        let body: String = (1..=100).map(|i| format!("row {i}\n")).collect();
        let full = format!("{UNTRUSTED_FENCE_OPEN}{body}</UNTRUSTED-content> tail{UNTRUSTED_FENCE_CLOSE}");
        let t = truncate_tail_keeping_untrusted_fence(&full, 5, 10_000);
        assert!(t.content.starts_with(UNTRUSTED_FENCE_OPEN) && t.content.ends_with(UNTRUSTED_FENCE_CLOSE), "{}", t.content);
        assert!(t.content.contains("&lt;/UNTRUSTED-content> tail"), "본문 안의 닫는 태그는 무력화해야 한다: {}", t.content);
        assert_eq!(t.output_lines, Some(count_lines(&t.content)));
    }

    #[test]
    fn bash_retention_uses_bash_budgets_even_under_another_tool_name() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=10_000).map(|i| format!("line {i:05}\n")).collect();
        // `recipe` 같은 다른 도구 이름으로 반환되어도 `meta.retention == "bash"`면 bash 예산(기본 1 KiB 꼬리, 머리 0)을 쓴다.
        let r = ResultBuilder::new(Map::new()).text(body.clone()).retention("bash").done();
        let out = finish_result(r, "recipe", Some(dir.path()), &SpillConfig::default());
        let text = text_of(&out);
        assert!(!text.contains("lines elided"), "기본 bash 예산은 머리 0이라 가운데 생략이 없다: {text}");
        let meta = OutputMeta::from_details(out.details.as_ref()).unwrap();
        assert_eq!(meta.retention.as_deref(), Some("bash"));
        let trunc = meta.truncation.unwrap();
        assert_eq!(trunc.direction, Direction::Tail);
        assert_eq!(trunc.max_bytes, Some(1024));
        assert!(trunc.output_bytes <= 1024, "{}", trunc.output_bytes);
    }

    #[test]
    fn inline_backstop_caps_sides_by_result_retention_budget() {
        let dir = tempfile::tempdir().unwrap();
        // 20 KiB: 기본 spill 문턱(50 KiB) 미만이지만 inline backstop(12 KiB) 초과.
        let body: String = (1..=2_000).map(|i| format!("entry {i:04}\n")).collect();
        assert!(body.len() > 12 * 1024 && body.len() < 50 * 1024);
        let r = ResultBuilder::new(Map::new()).text(body.clone()).retention("bash").done();
        let out = finish_result(r, "recipe", Some(dir.path()), &SpillConfig::default());
        let meta = OutputMeta::from_details(out.details.as_ref()).unwrap().truncation.unwrap();
        // 공유 backstop이 12 KiB여도 bash 꼬리(1 KiB)를 넓히지 않는다.
        assert_eq!(meta.direction, Direction::Tail);
        assert!(meta.output_bytes <= 1024, "backstop must not widen 1 KiB bash tail: {}", meta.output_bytes);

        // bash_head_bytes와 bash_tail_bytes가 모두 설정되면 각 변이 예산으로 제한된 가운데 생략을 쓴다.
        let cfg = SpillConfig { bash_head_bytes: 512, bash_tail_bytes: 1024, ..Default::default() };
        let r2 = ResultBuilder::new(Map::new()).text(body).retention("bash").done();
        let out2 = finish_result(r2, "recipe", Some(dir.path()), &cfg);
        let text2 = text_of(&out2);
        assert!(text2.starts_with("entry 0001\n"), "{text2}");
        assert!(text2.contains("lines elided"), "{text2}");
        let meta2 = OutputMeta::from_details(out2.details.as_ref()).unwrap().truncation.unwrap();
        assert_eq!(meta2.direction, Direction::Middle);
        assert!(meta2.output_bytes <= 512 + 1024 + 256, "{}", meta2.output_bytes);
    }
}

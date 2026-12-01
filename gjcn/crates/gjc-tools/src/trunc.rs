//! 줄·바이트 한도 절단. 원본 `packages/coding-agent/src/session/streaming-output.ts`의
//! `truncateHead`·`truncateTail`·`truncateMiddleWindows`·`truncateMiddle`와 읽기 창(`ReadWindow`)을 그대로 옮겼다.
//!
//! 줄 수는 원본처럼 `개행 수 + 1`로 센다(끝 개행 뒤의 빈 줄도 한 줄, 빈 글도 한 줄).
//! 바이트 수는 UTF-8 길이다. 원본은 UTF-16 문자열 위에서 돌지만 판정은 모두 UTF-8 바이트 수로 하므로
//! 결과가 같다(`truncateBytesWindowed`의 UTF-16 창은 바이트 창보다 좁지 않다).

use serde_json::{Map, Value, json};

use crate::truncate::format_bytes;

/// 원본 `DEFAULT_MAX_LINES`.
pub const DEFAULT_MAX_LINES: usize = 3000;
/// 원본 `DEFAULT_MAX_BYTES`.
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;

/// 절단 원인. 원본 `truncatedBy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    Lines,
    Bytes,
    Middle,
}

impl By {
    pub fn as_str(self) -> &'static str {
        match self {
            By::Lines => "lines",
            By::Bytes => "bytes",
            By::Middle => "middle",
        }
    }
}

/// 원본 `TruncationResult`. `None`은 원본에서 그 필드가 없다는 뜻이다.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TruncationResult {
    pub content: String,
    pub truncated: Option<bool>,
    pub truncated_by: Option<By>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: Option<usize>,
    pub output_bytes: Option<usize>,
    pub elided_lines: Option<usize>,
    pub elided_bytes: Option<usize>,
    pub last_line_partial: Option<bool>,
    pub first_line_exceeds_limit: Option<bool>,
    pub last_line_exceeds_limit: Option<bool>,
}

impl TruncationResult {
    /// 잘렸는가(원본 `result.truncated`의 참 판정).
    pub fn is_truncated(&self) -> bool {
        self.truncated == Some(true)
    }

    /// 원본 `outputLineCount`: `outputLines`가 없으면 내용에서 센다.
    pub fn output_line_count(&self) -> usize {
        self.output_lines.unwrap_or_else(|| if self.content.is_empty() { 0 } else { count_lines(&self.content) })
    }

    /// 원본 `outputByteCount`.
    pub fn output_byte_count(&self) -> usize {
        self.output_bytes.unwrap_or(self.content.len())
    }

    /// 세션 파일의 `details.truncation`에 들어가는 모양. 없는 필드는 쓰지 않는다.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("content".into(), json!(self.content));
        if let Some(v) = self.truncated {
            m.insert("truncated".into(), json!(v));
        }
        if let Some(v) = self.truncated_by {
            m.insert("truncatedBy".into(), json!(v.as_str()));
        }
        m.insert("totalLines".into(), json!(self.total_lines));
        m.insert("totalBytes".into(), json!(self.total_bytes));
        let opt_num = [("outputLines", self.output_lines), ("outputBytes", self.output_bytes), ("elidedLines", self.elided_lines), ("elidedBytes", self.elided_bytes)];
        for (k, v) in opt_num {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        }
        let opt_bool = [("lastLinePartial", self.last_line_partial), ("firstLineExceedsLimit", self.first_line_exceeds_limit), ("lastLineExceedsLimit", self.last_line_exceeds_limit)];
        for (k, v) in opt_bool {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        }
        Value::Object(m)
    }
}

/// 원본 `countNewlines(content) + 1`.
pub fn count_lines(s: &str) -> usize {
    gjc_hot::count_newlines(s.as_bytes()) + 1
}

/// 원본 `noTruncResult`.
pub fn no_trunc_result(content: &str, total_lines: usize, total_bytes: usize) -> TruncationResult {
    TruncationResult { content: content.to_string(), total_lines, total_bytes, ..Default::default() }
}

/// 원본 `truncateTailBytes`: 끝에서 `max_bytes` 바이트를 남기되 UTF-8 경계까지 앞으로 민다. `(글, 바이트 수)`.
pub fn truncate_tail_bytes(s: &str, max_bytes: usize) -> (String, usize) {
    if max_bytes == 0 {
        return (String::new(), 0);
    }
    if s.len() <= max_bytes {
        return (s.to_string(), s.len());
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    let out = s.get(start..).unwrap_or("");
    (out.to_string(), out.len())
}

/// [`truncate_tail_bytes`]의 바이트 판. 잘못된 UTF-8은 대체 문자로 바꾼다(원본 `Buffer.toString("utf-8")`).
pub fn truncate_tail_bytes_raw(b: &[u8], max_bytes: usize) -> (String, usize) {
    if max_bytes == 0 {
        return (String::new(), 0);
    }
    if b.len() <= max_bytes {
        return (String::from_utf8_lossy(b).into_owned(), b.len());
    }
    let mut start = b.len() - max_bytes;
    while b.get(start).is_some_and(|c| c & 0xc0 == 0x80) {
        start += 1;
    }
    let out = b.get(start..).unwrap_or_default();
    (String::from_utf8_lossy(out).into_owned(), out.len())
}

/// 원본 `truncateHeadBytes`의 바이트 판: 앞에서 `max_bytes` 바이트를 남기되 UTF-8 경계까지 뒤로 당긴다.
/// 버퍼가 한도 안이면 그대로 풀어 쓴다(끝이 글자 중간이면 대체 문자가 붙는다. 원본과 같다).
pub fn truncate_head_bytes_raw(b: &[u8], max_bytes: usize) -> (String, usize) {
    if max_bytes == 0 {
        return (String::new(), 0);
    }
    if b.len() <= max_bytes {
        return (String::from_utf8_lossy(b).into_owned(), b.len());
    }
    let mut end = max_bytes;
    while end > 0 && b.get(end).is_some_and(|c| c & 0xc0 == 0x80) {
        end -= 1;
    }
    let out = b.get(..end).unwrap_or_default();
    (String::from_utf8_lossy(out).into_owned(), out.len())
}

/// 원본 `truncateHead`: 처음 N줄·N바이트. 줄을 쪼개지 않는다. 첫 줄이 한도를 넘으면 빈 내용에 `firstLineExceedsLimit`.
pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let total_bytes = content.len();
    let total_lines = count_lines(content);
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return no_trunc_result(content, total_lines, total_bytes);
    }
    let bytes = content.as_bytes();
    let mut included = 0usize;
    let mut used = 0usize;
    let mut cut = 0usize;
    let mut cursor = 0usize;
    let mut by = By::Lines;
    while included < max_lines {
        let nl = gjc_hot::find(bytes.get(cursor..).unwrap_or_default(), b"\n").map(|p| cursor + p);
        let line_end = nl.unwrap_or(content.len());
        let sep = usize::from(included > 0);
        // 원본 `remaining = maxBytes - bytesUsed - sepBytes`가 음수면 바이트 한도로 멈춘다.
        let Some(remaining) = max_bytes.checked_sub(used + sep) else {
            by = By::Bytes;
            break;
        };
        let line_bytes = line_end - cursor;
        if line_bytes > remaining {
            by = By::Bytes;
            if included == 0 {
                return TruncationResult {
                    content: String::new(),
                    truncated: Some(true),
                    truncated_by: Some(By::Bytes),
                    total_lines,
                    total_bytes,
                    output_lines: Some(0),
                    output_bytes: Some(0),
                    last_line_partial: Some(false),
                    first_line_exceeds_limit: Some(true),
                    ..Default::default()
                };
            }
            break;
        }
        used += sep + line_bytes;
        included += 1;
        cut = line_end;
        match nl {
            None => break,
            Some(p) => cursor = p + 1,
        }
    }
    if included >= max_lines && used <= max_bytes {
        by = By::Lines;
    }
    TruncationResult {
        content: content.get(..cut).unwrap_or("").to_string(),
        truncated: Some(true),
        truncated_by: Some(by),
        total_lines,
        total_bytes,
        output_lines: Some(included),
        output_bytes: Some(used),
        last_line_partial: Some(false),
        first_line_exceeds_limit: Some(false),
        ..Default::default()
    }
}

/// 원본 `truncateTail`: 마지막 N줄·N바이트. 마지막 줄 하나가 한도를 넘으면 그 줄의 끝부분만 남긴다(`lastLinePartial`).
pub fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let total_bytes = content.len();
    let total_lines = count_lines(content);
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return no_trunc_result(content, total_lines, total_bytes);
    }
    let bytes = content.as_bytes();
    let mut included = 0usize;
    let mut used = 0usize;
    let mut start_index = content.len();
    let mut end = content.len();
    let mut by = By::Lines;
    while included < max_lines {
        let nl = bytes.get(..end).and_then(|h| h.iter().rposition(|&c| c == b'\n'));
        let line_start = nl.map_or(0, |p| p + 1);
        let sep = usize::from(included > 0);
        let Some(remaining) = max_bytes.checked_sub(used + sep) else {
            by = By::Bytes;
            break;
        };
        let line_bytes = end - line_start;
        if line_bytes > remaining {
            by = By::Bytes;
            if included == 0 {
                let (text, n) = truncate_tail_bytes(content.get(line_start..end).unwrap_or(""), max_bytes);
                return TruncationResult {
                    content: text,
                    truncated: Some(true),
                    truncated_by: Some(By::Bytes),
                    total_lines,
                    total_bytes,
                    output_lines: Some(1),
                    output_bytes: Some(n),
                    last_line_partial: Some(true),
                    first_line_exceeds_limit: Some(false),
                    last_line_exceeds_limit: Some(true),
                    ..Default::default()
                };
            }
            break;
        }
        used += sep + line_bytes;
        included += 1;
        start_index = line_start;
        match nl {
            None => break,
            Some(p) => end = p,
        }
    }
    if included >= max_lines && used <= max_bytes {
        by = By::Lines;
    }
    TruncationResult {
        content: content.get(start_index..).unwrap_or("").to_string(),
        truncated: Some(true),
        truncated_by: Some(by),
        total_lines,
        total_bytes,
        output_lines: Some(included),
        output_bytes: Some(used),
        last_line_partial: Some(false),
        first_line_exceeds_limit: Some(false),
        ..Default::default()
    }
}

/// 원본 `Number.prototype.toLocaleString()`(en-US): 세 자리마다 쉼표.
pub fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 원본 `formatMiddleElisionMarker`.
pub fn format_middle_elision_marker(elided_lines: usize, elided_bytes: usize) -> String {
    format!("[… {} line{} elided ({}) …]", group_thousands(elided_lines), if elided_lines == 1 { "" } else { "s" }, format_bytes(elided_bytes))
}

/// 원본 `ReadSegment`: 창이 남긴 원문 조각. 줄 번호는 1부터, 양 끝 포함.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// `Some(n)`이면 한 줄의 일부(`partial-line`)이고 `n`은 그 줄의 원래 바이트 수다.
    pub source_line_bytes: Option<usize>,
    pub content: String,
    pub lines: usize,
    pub bytes: usize,
    pub start_line: usize,
    pub end_line: usize,
}

impl Segment {
    pub fn is_partial(&self) -> bool {
        self.source_line_bytes.is_some()
    }

    /// 원본 `linesOfSegment`.
    pub fn line_texts(&self) -> Vec<&str> {
        self.content.split('\n').collect()
    }
}

/// 원본 `ReadWindow["kind"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Full,
    HeadOnly,
    TailOnly,
    Middle,
}

/// 원본 `ReadWindow`. 원본이 숨은 속성으로 붙이는 `maxBytes`·`truncatedBy`·`outputLinesOverride`·`outputBytesOverride`도 필드로 둔다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadWindow {
    pub kind: WindowKind,
    pub head: Option<Segment>,
    pub tail: Option<Segment>,
    pub elided_lines: usize,
    pub elided_bytes: usize,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub max_bytes: Option<usize>,
    pub truncated_by: Option<By>,
    pub output_lines_override: Option<usize>,
    pub output_bytes_override: Option<usize>,
}

impl ReadWindow {
    /// 원본 `fullReadWindow`.
    pub fn full(content: &str, total_lines: usize, total_bytes: usize) -> Self {
        Self {
            kind: WindowKind::Full,
            head: Some(Segment { source_line_bytes: None, content: content.to_string(), lines: total_lines, bytes: total_bytes, start_line: 1, end_line: total_lines }),
            tail: None,
            elided_lines: 0,
            elided_bytes: 0,
            total_lines,
            total_bytes,
            max_bytes: None,
            truncated_by: None,
            output_lines_override: None,
            output_bytes_override: None,
        }
    }

    /// 원본 `windowSegments`: 머리, 꼬리 순으로 있는 것만.
    pub fn segments(&self) -> Vec<&Segment> {
        [self.head.as_ref(), self.tail.as_ref()].into_iter().flatten().collect()
    }

    /// 원본 `windowHasPartialSegment`.
    pub fn has_partial_segment(&self) -> bool {
        self.segments().iter().any(|s| s.is_partial())
    }

    /// 원본 `partialTailOf`.
    pub fn partial_tail(&self) -> Option<&Segment> {
        self.tail.as_ref().filter(|t| t.is_partial())
    }

    /// 원본 `rebaseWindow`: 줄 번호를 `offset`만큼 옮긴다(음수도 된다).
    pub fn rebased(&self, offset: isize) -> Self {
        let shift = |n: usize| n.saturating_add_signed(offset);
        let seg = |s: &Segment| Segment { start_line: shift(s.start_line), end_line: shift(s.end_line), ..s.clone() };
        Self { head: self.head.as_ref().map(seg), tail: self.tail.as_ref().map(seg), ..self.clone() }
    }

    /// 원본 `windowOutputLines`.
    pub fn output_lines(&self) -> usize {
        let lines = |s: &Option<Segment>| s.as_ref().map_or(0, |s| s.lines);
        match self.kind {
            WindowKind::Full | WindowKind::HeadOnly => lines(&self.head),
            WindowKind::TailOnly => lines(&self.tail),
            WindowKind::Middle => lines(&self.head) + lines(&self.tail) + usize::from(self.elided_lines > 0),
        }
    }

    /// 원본 `windowOutputBytes`.
    pub fn output_bytes(&self) -> usize {
        let bytes = |s: &Option<Segment>| s.as_ref().map_or(0, |s| s.bytes);
        match self.kind {
            WindowKind::Full | WindowKind::HeadOnly => bytes(&self.head),
            WindowKind::TailOnly => bytes(&self.tail),
            WindowKind::Middle if self.elided_lines == 0 => bytes(&self.head) + bytes(&self.tail) + 1,
            WindowKind::Middle => bytes(&self.head) + bytes(&self.tail) + format_middle_elision_marker(self.elided_lines, self.elided_bytes).len() + 2,
        }
    }

    /// 원본 `makeWindowResult`.
    pub fn to_result(&self, content: &str) -> TruncationResult {
        let middle = self.kind == WindowKind::Middle;
        TruncationResult {
            content: content.to_string(),
            truncated: Some(self.kind != WindowKind::Full),
            truncated_by: Some(self.truncated_by.unwrap_or(if middle { By::Middle } else { By::Lines })),
            total_lines: self.total_lines,
            total_bytes: self.total_bytes,
            output_lines: Some(self.output_lines()),
            output_bytes: Some(self.output_bytes()),
            elided_lines: middle.then_some(self.elided_lines),
            elided_bytes: middle.then_some(self.elided_bytes),
            last_line_partial: Some(self.has_partial_segment()),
            first_line_exceeds_limit: Some(false),
            last_line_exceeds_limit: self.partial_tail().map(|_| true),
        }
    }
}

/// 원본 `makeReadSegment`.
fn make_segment(result: &TruncationResult, start_line: usize, total_lines: usize, source: &str) -> Option<Segment> {
    let lines = result.output_line_count();
    if lines == 0 {
        return None;
    }
    let bytes = result.output_byte_count();
    let end_line = total_lines.min(start_line + lines - 1);
    if result.last_line_partial == Some(true) {
        let line_start = source.rfind('\n').map_or(0, |p| p + 1);
        return Some(Segment { source_line_bytes: Some(source.len() - line_start), content: result.content.clone(), lines: 1, bytes, start_line: end_line, end_line });
    }
    Some(Segment { source_line_bytes: None, content: result.content.clone(), lines, bytes, start_line, end_line })
}

/// [`truncate_middle_windows`]·[`truncate_middle`]의 예산. 원본 `TruncationOptions`의 가운데 생략용 필드.
#[derive(Debug, Clone, Copy)]
pub struct MiddleBudget {
    pub max_lines: usize,
    pub max_bytes: usize,
    /// 원본 `maxHeadBytes`(기본 `floor(maxBytes / 2)`).
    pub max_head_bytes: Option<usize>,
    /// 원본 `maxHeadLines`(기본 `max(1, floor(maxLines / 2))`).
    pub max_head_lines: Option<usize>,
}

impl MiddleBudget {
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self { max_lines, max_bytes, max_head_bytes: None, max_head_lines: None }
    }

    /// `(머리 바이트, 꼬리 바이트, 머리 줄, 꼬리 줄)`.
    fn split(&self) -> (usize, usize, usize, usize) {
        let head_bytes = self.max_head_bytes.unwrap_or(self.max_bytes / 2);
        let tail_bytes = self.max_bytes.saturating_sub(head_bytes);
        let head_lines = self.max_head_lines.unwrap_or((self.max_lines / 2).max(1));
        let tail_lines = self.max_lines.saturating_sub(head_lines);
        (head_bytes, tail_bytes, head_lines, tail_lines)
    }
}

/// `x || y`(원본의 0 대체).
fn or_else_zero(x: usize, y: usize) -> usize {
    if x == 0 { y } else { x }
}

/// 원본 `truncateMiddleWindows`: 머리 창과 꼬리 창을 남기고 가운데를 뺀다. 남긴 창의 줄 좌표를 함께 돌려준다.
pub fn truncate_middle_windows(content: &str, budget: MiddleBudget) -> ReadWindow {
    let (head_bytes, tail_bytes, head_lines, tail_lines) = budget.split();
    let total_bytes = content.len();
    let total_lines = count_lines(content);
    if total_bytes <= budget.max_bytes && total_lines <= budget.max_lines {
        return ReadWindow::full(content, total_lines, total_bytes);
    }

    let one_sided = |kind: WindowKind, result: &TruncationResult, start_line: usize| -> ReadWindow {
        let lines = result.output_line_count();
        let bytes = result.output_byte_count();
        let segment = make_segment(result, start_line, total_lines, content);
        let (head, tail) = if kind == WindowKind::HeadOnly { (segment, None) } else { (None, segment) };
        ReadWindow {
            kind,
            head,
            tail,
            elided_lines: total_lines.saturating_sub(lines),
            elided_bytes: total_bytes.saturating_sub(bytes),
            total_lines,
            total_bytes,
            max_bytes: None,
            truncated_by: Some(if result.truncated_by == Some(By::Lines) { By::Lines } else { By::Bytes }),
            output_lines_override: None,
            output_bytes_override: None,
        }
    };
    // 원본 `totalLines - outputLineCount(tail) + 1`.
    let tail_start_of = |tail: &TruncationResult| (total_lines + 1).saturating_sub(tail.output_line_count());

    if head_bytes == 0 || head_lines == 0 {
        let tail = truncate_tail(content, or_else_zero(tail_lines, budget.max_lines), or_else_zero(tail_bytes, budget.max_bytes));
        return one_sided(WindowKind::TailOnly, &tail, tail_start_of(&tail));
    }
    if tail_bytes == 0 || tail_lines == 0 {
        let head = truncate_head(content, head_lines, head_bytes);
        return one_sided(WindowKind::HeadOnly, &head, 1);
    }

    let head = truncate_head(content, head_lines, head_bytes);
    let tail = truncate_tail(content, tail_lines, tail_bytes);
    let head_kept = head.output_line_count();
    let tail_kept = tail.output_line_count();
    if head_kept == 0 || head.first_line_exceeds_limit == Some(true) {
        return one_sided(WindowKind::TailOnly, &tail, tail_start_of(&tail));
    }
    if tail_kept == 0 {
        return one_sided(WindowKind::HeadOnly, &head, 1);
    }

    let tail_start = tail_start_of(&tail);
    let tail_partial = tail.last_line_partial == Some(true);
    if head_kept + tail_kept >= total_lines && !tail_partial {
        return ReadWindow::full(content, total_lines, total_bytes);
    }
    let (Some(head_window), Some(tail_window)) = (make_segment(&head, 1, total_lines, content), make_segment(&tail, tail_start, total_lines, content)) else {
        return ReadWindow::full(content, total_lines, total_bytes);
    };
    let head_bytes_kept = head.output_byte_count();
    let partial_source_bytes = tail_window.source_line_bytes.unwrap_or(tail_window.bytes);
    let elided_lines = if tail_partial { tail_start.saturating_sub(head_kept + 1) } else { total_lines.saturating_sub(head_kept + tail_kept) };
    let elided_bytes = if tail_partial { total_bytes.saturating_sub(head_bytes_kept + partial_source_bytes) } else { total_bytes.saturating_sub(head_bytes_kept + tail.output_byte_count()) };
    ReadWindow {
        kind: WindowKind::Middle,
        head: Some(head_window),
        tail: Some(tail_window),
        elided_lines,
        elided_bytes,
        total_lines,
        total_bytes,
        max_bytes: None,
        truncated_by: Some(By::Middle),
        output_lines_override: None,
        output_bytes_override: None,
    }
}

/// 원본 `truncateMiddle`: 머리 + 생략 표시 줄 + 꼬리를 한 글로 돌려준다.
pub fn truncate_middle(content: &str, budget: MiddleBudget) -> TruncationResult {
    let (head_bytes, tail_bytes, head_lines, tail_lines) = budget.split();
    let windows = truncate_middle_windows(content, budget);
    match windows.kind {
        WindowKind::Full => no_trunc_result(content, windows.total_lines, windows.total_bytes),
        WindowKind::TailOnly => truncate_tail(content, or_else_zero(tail_lines, budget.max_lines), or_else_zero(tail_bytes, budget.max_bytes)),
        WindowKind::HeadOnly => truncate_head(content, head_lines, head_bytes),
        WindowKind::Middle => {
            let (Some(head), Some(tail)) = (&windows.head, &windows.tail) else {
                return no_trunc_result(content, windows.total_lines, windows.total_bytes);
            };
            if head.lines + tail.lines >= windows.total_lines {
                return no_trunc_result(content, windows.total_lines, windows.total_bytes);
            }
            let elided_lines = windows.total_lines - head.lines - tail.lines;
            let elided_bytes = if tail.is_partial() { windows.total_bytes.saturating_sub(head.bytes + tail.bytes) } else { windows.elided_bytes };
            let marker = format_middle_elision_marker(elided_lines, elided_bytes);
            TruncationResult {
                content: format!("{}\n{marker}\n{}", head.content, tail.content),
                truncated: Some(true),
                truncated_by: Some(By::Middle),
                total_lines: windows.total_lines,
                total_bytes: windows.total_bytes,
                output_lines: Some(head.lines + tail.lines + 1),
                output_bytes: Some(head.bytes + tail.bytes + marker.len() + 2),
                elided_lines: Some(elided_lines),
                elided_bytes: Some(elided_bytes),
                last_line_partial: Some(tail.is_partial()),
                first_line_exceeds_limit: Some(false),
                last_line_exceeds_limit: tail.is_partial().then_some(true),
            }
        }
    }
}

/// 원본 `selectReadWindow`(`tools/read.ts`): `both`면 가운데 생략 창, 아니면 앞이나 뒤에서 고른 창.
pub fn select_read_window(text: &str, all_lines: &[&str], direction: crate::truncate::Direction, budget_lines: usize, budget_bytes: usize) -> ReadWindow {
    match direction {
        crate::truncate::Direction::Both => truncate_middle_windows(text, MiddleBudget::new(budget_lines, budget_bytes)),
        crate::truncate::Direction::Head => select_receipt_window(all_lines, false, budget_lines, budget_bytes),
        crate::truncate::Direction::Last => select_receipt_window(all_lines, true, budget_lines, budget_bytes),
    }
}

/// 원본 `truncateTextWithSecretAwareness`(비밀값이 없을 때의 길): 줄마다 길이가 `max_chars`를 넘으면 그만큼만 남기고 `…`를 붙인다.
/// 길이는 원본처럼 UTF-16 단위로 센다.
///
/// 원본과 다른 점: 자를 자리가 서로게이트 쌍 가운데면 원본은 앞쪽 반만 남기지만(깨진 글자), 여기서는 그 글자를 통째로 뺀다.
/// 비밀값을 피해 자르는 길(`secrets.enabled`)은 구현하지 않았다.
pub fn truncate_text_columns(text: &str, max_chars: usize) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut was_truncated = false;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        // UTF-8 바이트 수는 UTF-16 단위 수보다 작지 않으므로 바이트가 한도 안이면 볼 것도 없다.
        if line.len() <= max_chars {
            out.push_str(line);
            continue;
        }
        let mut units = 0usize;
        let mut cut = None;
        for (at, ch) in line.char_indices() {
            if units + ch.len_utf16() > max_chars {
                cut = Some(at);
                break;
            }
            units += ch.len_utf16();
        }
        match cut {
            Some(at) => {
                out.push_str(line.get(..at).unwrap_or(line));
                out.push('…');
                was_truncated = true;
            }
            None => out.push_str(line),
        }
    }
    (out, was_truncated)
}

/// 원본 `selectReceiptWindow`(`tools/read.ts`): 줄 목록에서 앞 또는 뒤부터 예산만큼 고른다. 줄을 쪼개지 않는다.
pub fn select_receipt_window(all_lines: &[&str], tail: bool, budget_lines: usize, budget_bytes: usize) -> ReadWindow {
    let total_lines = all_lines.len();
    let full_content = all_lines.join("\n");
    let total_bytes = full_content.len();
    let mut picked: Vec<&str> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated_by: Option<By> = None;
    let order: Box<dyn Iterator<Item = &&str>> = if tail { Box::new(all_lines.iter().rev()) } else { Box::new(all_lines.iter()) };
    for line in order {
        if picked.len() >= budget_lines {
            truncated_by = Some(By::Lines);
            break;
        }
        let line_bytes = line.len() + usize::from(!picked.is_empty());
        if bytes + line_bytes > budget_bytes {
            truncated_by = Some(By::Bytes);
            break;
        }
        picked.push(line);
        bytes += line_bytes;
    }
    if tail {
        picked.reverse();
    }
    if picked.len() == total_lines {
        return ReadWindow::full(&full_content, total_lines, total_bytes);
    }
    let start_line = if tail { total_lines - picked.len() + 1 } else { 1 };
    let segment = (!picked.is_empty()).then(|| Segment {
        source_line_bytes: None,
        content: picked.join("\n"),
        lines: picked.len(),
        bytes,
        start_line,
        end_line: start_line + picked.len() - 1,
    });
    let (head, tail_seg) = if tail { (None, segment) } else { (segment, None) };
    ReadWindow {
        kind: if tail { WindowKind::TailOnly } else { WindowKind::HeadOnly },
        head,
        tail: tail_seg,
        elided_lines: total_lines - picked.len(),
        elided_bytes: total_bytes.saturating_sub(bytes),
        total_lines,
        total_bytes,
        max_bytes: None,
        truncated_by,
        output_lines_override: None,
        output_bytes_override: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 줄_수는_개행_수에_하나를_더한다() {
        assert_eq!(count_lines(""), 1);
        assert_eq!(count_lines("a\n"), 2);
        assert_eq!(count_lines("a\nb"), 2);
    }

    #[test]
    fn 머리_절단은_줄을_쪼개지_않는다() {
        let t = truncate_head("aaaa\nbbbb\ncccc", 100, 7);
        assert_eq!((t.content.as_str(), t.truncated_by, t.output_lines, t.output_bytes), ("aaaa", Some(By::Bytes), Some(1), Some(4)));
        let t = truncate_head("1\n2\n3\n4", 2, 1000);
        assert_eq!((t.content.as_str(), t.truncated_by, t.total_lines), ("1\n2", Some(By::Lines), 4));
    }

    #[test]
    fn 머리_절단에서_첫_줄이_한도를_넘으면_빈_내용이다() {
        let t = truncate_head("aaaaaaaaaa\nb", 100, 4);
        assert_eq!((t.content.as_str(), t.first_line_exceeds_limit, t.output_lines), ("", Some(true), Some(0)));
    }

    #[test]
    fn 꼬리_절단에서_마지막_줄이_한도를_넘으면_끝부분만_남는다() {
        let s = format!("x\n{}", "가".repeat(10));
        let t = truncate_tail(&s, 100, 10);
        assert_eq!((t.content.as_str(), t.last_line_partial, t.output_bytes, t.last_line_exceeds_limit), ("가가가", Some(true), Some(9), Some(true)));
    }

    #[test]
    fn 꼬리_절단은_줄_수와_바이트_가운데_먼저_걸린_것을_원인으로_적는다() {
        let t = truncate_tail("1\n2\n3\n4\n5", 2, 1000);
        assert_eq!((t.content.as_str(), t.truncated_by), ("4\n5", Some(By::Lines)));
        let t = truncate_tail("aaaa\nbbbb\ncccc", 100, 8);
        assert_eq!((t.content.as_str(), t.truncated_by, t.output_bytes), ("cccc", Some(By::Bytes), Some(4)));
    }

    #[test]
    fn 가운데_생략은_표시_줄에_줄_수와_바이트를_적는다() {
        let body: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let t = truncate_middle(&body, MiddleBudget::new(10, 10_000));
        assert_eq!(t.truncated_by, Some(By::Middle));
        assert!(t.content.starts_with("line 1\nline 2\nline 3\nline 4\nline 5\n[… 91 lines elided ("), "{}", t.content);
        assert!(t.content.ends_with("…]\nline 97\nline 98\nline 99\nline 100\n"), "{}", t.content);
        assert_eq!((t.output_lines, t.elided_lines), (Some(11), Some(91)));
    }

    #[test]
    fn 가운데_생략에서_첫_줄이_머리_예산을_넘으면_꼬리만_남는다() {
        let body = format!("{}\nafter 1\nafter 2\n", "x".repeat(5000));
        let w = truncate_middle_windows(&body, MiddleBudget::new(100, 1000));
        assert_eq!(w.kind, WindowKind::TailOnly);
        let tail = w.tail.unwrap();
        assert_eq!((tail.content.as_str(), tail.start_line, tail.end_line), ("after 1\nafter 2\n", 2, 4));
    }

    #[test]
    fn 열_절단은_utf16_단위로_세고_말줄임표를_붙인다() {
        assert_eq!(truncate_text_columns("abcdef\n가나다라\nxy", 3), ("abc…\n가나다…\nxy".to_string(), true));
        assert_eq!(truncate_text_columns("가나다", 3), ("가나다".to_string(), false), "한글 세 글자는 9바이트지만 3단위다");
        // 이모지는 2단위다. 2단위 한도면 하나만 남는다.
        assert_eq!(truncate_text_columns("😀😀", 2), ("😀…".to_string(), true));
    }

    #[test]
    fn 천_단위_쉼표() {
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1000), "1,000");
        assert_eq!(group_thousands(1234567), "1,234,567");
        assert_eq!(format_middle_elision_marker(1, 10), "[… 1 line elided (10B) …]");
    }

    #[test]
    fn 영수증_창은_앞이나_뒤에서_예산만큼_고른다() {
        let lines: Vec<String> = (1..=10).map(|i| format!("l{i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let w = select_receipt_window(&refs, true, 3, 1000);
        let tail = w.tail.clone().unwrap();
        assert_eq!((w.kind, tail.content.as_str(), tail.start_line, tail.end_line, w.truncated_by), (WindowKind::TailOnly, "l8\nl9\nl10", 8, 10, Some(By::Lines)));
        let w = select_receipt_window(&refs, false, 100, 5);
        let head = w.head.clone().unwrap();
        assert_eq!((w.kind, head.content.as_str(), w.truncated_by), (WindowKind::HeadOnly, "l1\nl2", Some(By::Bytes)));
        assert_eq!(select_receipt_window(&refs, false, 100, 1000).kind, WindowKind::Full);
    }
}

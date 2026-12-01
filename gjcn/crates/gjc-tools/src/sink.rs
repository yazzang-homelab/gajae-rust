//! 실행 도구의 출력 싱크. 원본 `OutputSink`(`session/streaming-output.ts:1367`)를 옮겼다.
//!
//! - 들어온 바이트를 UTF-8로 풀고(조각 경계에 걸친 글자는 다음 조각과 이어 푼다), 제어열을 지운 뒤 줄마다 바이트 상한을 건다.
//!   상한을 넘는 줄은 `…` 하나로 끝내고 다음 개행까지 버린다.
//! - 보이는 글은 꼬리 창(`spill_threshold` 바이트)만 남긴다. 창을 넘기거나 줄을 잘랐으면 `truncated`다.
//! - 전체 통계(`total_bytes`·`total_lines`)는 지우기 전의 글 기준이고, 산출물에도 지우기 전의 글이 간다.
//! - 산출물은 꼬리 창을 넘기거나 줄을 잘랐을 때만 만든다(원본 `#shouldPublishTerminalArtifact`). 그 전까지의 글은
//!   메모리에 둔다. 10 MiB를 넘는 부분은 버리고 끝에 잘렸다는 줄을 적는다.
//! - 산출물 번호를 정하는 때는 두 가지다.
//!   - 기본(원본 `artifactPath`, eval): 조건이 처음 맞은 때 파일을 열어 흘려 쓴다.
//!   - [`OutputSink::publish_at_end`](원본 `artifactPublisher`, bash·ssh): 끝날 때(`dump`) 조건을 다시 보고 한 번에 낸다.
//!     minimizer가 `replace`로 글을 줄이면 잘림이 풀려 산출물을 내지 않고, 원본 출력 저장이 먼저 번호를 받는다.
//!
//! # 미구현
//! - 비밀값을 피해 자르는 처리(`secrets.enabled`),
//!   sixel 통과(`PI_ALLOW_SIXEL`), 조각 묶어 지우기(`PI_OUTPUT_SANITIZE_COALESCE`).

use std::io::Write as _;
use std::path::PathBuf;

use gjc_core::sanitize_text;
use gjc_hot::count_newlines;

use crate::artifact::{self, ARTIFACT_MAX_BYTES};
use crate::trunc::{truncate_head_bytes_raw, truncate_tail_bytes};

const ELLIPSIS: &str = "…";
/// 원본 `ARTIFACT_WRITER_DIAGNOSTIC_MAX_BYTES`.
const DIAGNOSTIC_MAX_BYTES: usize = 512;

/// 원본 `OutputSummary`에서 쓰이는 값.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputSummary {
    pub output: String,
    pub truncated: bool,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// 가운데 생략이 일어났을 때 빠진 바이트·줄(원본 `elidedBytes`·`elidedLines`). 머리 창을 걸지 않았거나 생략이 없으면 `None`.
    pub elided_bytes: Option<usize>,
    pub elided_lines: Option<usize>,
    pub column_dropped_bytes: Option<usize>,
    pub column_truncated_lines: Option<usize>,
    pub artifact_truncated_bytes: Option<usize>,
    pub artifact_failure_diagnostic: Option<String>,
    pub artifact_id: Option<String>,
}

enum ArtifactState {
    /// 아직 열지 않았다. 지금까지의 글(상한 안)을 들고 있다.
    Pending(Vec<u8>),
    Open { id: String, file: std::fs::File },
    /// 열기나 쓰기에 실패했다. 더 쓰지 않는다.
    Failed,
}

/// 걸러낸 조각마다 불리는 갈고리 형.
type RawHook = Box<dyn FnMut(&str) + Send>;

/// 출력 싱크. `push`로 바이트를 넣고 `dump`로 요약을 얻는다.
pub struct OutputSink {
    spill_threshold: usize,
    max_columns: usize,
    artifacts_dir: Option<PathBuf>,
    tool_type: &'static str,

    /// 조각 끝에 걸려 아직 풀지 못한 UTF-8 바이트(최대 3).
    carry: Vec<u8>,
    tail: String,
    /// 머리 창(원본 `headBytes`): 처음 `head_limit` 바이트를 따로 남긴다. 0이면 쓰지 않는다.
    head_limit: usize,
    head: String,
    head_retention_disabled: bool,
    total_bytes: usize,
    total_newlines: usize,
    processed_bytes: usize,
    processed_newlines: usize,
    saw_data: bool,
    truncated: bool,

    current_line_bytes: usize,
    column_ellipsis_added: bool,
    column_dropped_bytes: usize,
    column_truncated_lines: usize,

    artifact: ArtifactState,
    /// 산출물을 `dump`에서만 낸다(원본 `artifactPublisher` 경로).
    publish_at_end: bool,
    artifact_bytes: usize,
    artifact_truncated_bytes: usize,
    artifact_failure: Option<String>,
    /// 걸러낸 조각마다 불리는 갈고리(원본 `onRawChunk`).
    raw_hook: Option<RawHook>,
}

/// `bytes`의 끝에서 아직 완성되지 않은 UTF-8 글자의 시작 위치. 없으면 `bytes.len()`.
fn incomplete_suffix_start(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let Some(&b) = bytes.get(len - back) else { break };
        if b & 0xc0 == 0x80 {
            continue;
        }
        let need = if b >= 0xf0 {
            4
        } else if b >= 0xe0 {
            3
        } else if b >= 0xc0 {
            2
        } else {
            1
        };
        return if need > back { len - back } else { len };
    }
    len
}

impl OutputSink {
    /// `spill_threshold`: 꼬리 창 바이트. `max_columns`: 한 줄의 바이트 상한(0이면 걸지 않는다).
    /// `artifacts_dir`가 없으면 산출물을 만들지 않는다.
    pub fn new(spill_threshold: usize, max_columns: usize, artifacts_dir: Option<PathBuf>, tool_type: &'static str) -> Self {
        Self {
            spill_threshold,
            max_columns,
            artifacts_dir,
            tool_type,
            carry: Vec::new(),
            tail: String::new(),
            head_limit: 0,
            head: String::new(),
            head_retention_disabled: false,
            total_bytes: 0,
            total_newlines: 0,
            processed_bytes: 0,
            processed_newlines: 0,
            saw_data: false,
            truncated: false,
            current_line_bytes: 0,
            column_ellipsis_added: false,
            column_dropped_bytes: 0,
            column_truncated_lines: 0,
            artifact: ArtifactState::Pending(Vec::new()),
            publish_at_end: false,
            artifact_bytes: 0,
            artifact_truncated_bytes: 0,
            artifact_failure: None,
            raw_hook: None,
        }
    }

    /// 머리 창 크기를 건다(원본 `headBytes`, 설정 `tools.artifactHeadBytes`). 처음 `bytes` 바이트가 가운데 생략과 상관없이 남는다.
    pub fn with_head_bytes(mut self, bytes: usize) -> Self {
        self.head_limit = bytes;
        self
    }

    /// 산출물을 끝날 때(`dump`)만 낸다(원본 `artifactPublisher`: bash·ssh). 실행 중에는 번호를 잡지 않고 글을 메모리에 둔다.
    pub fn publish_at_end(mut self) -> Self {
        self.publish_at_end = true;
        self
    }

    /// 걸러낸(sanitize) 조각을 그대로 받는 갈고리를 건다(원본 `onRawChunk`: 작업 출력 보관용).
    pub fn set_raw_hook(&mut self, hook: Box<dyn FnMut(&str) + Send>) {
        self.raw_hook = Some(hook);
    }

    /// 지금까지의 전체 바이트 수(지우기 전).
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// 지금 남아 있는 꼬리 글(진행 중 갱신용).
    pub fn preview(&self) -> &str {
        &self.tail
    }

    /// 바이트 조각을 넣는다. 원본 `createInput`의 스트림 디코더처럼 조각 끝에 걸린 글자는 다음 조각과 이어 푼다.
    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let mut bytes = std::mem::take(&mut self.carry);
        bytes.extend_from_slice(chunk);
        let cut = incomplete_suffix_start(&bytes);
        self.carry = bytes.split_off(cut);
        if !bytes.is_empty() {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            self.ingest(&text);
        }
    }

    /// 원본 `#ingest`.
    fn ingest(&mut self, raw: &str) {
        let sanitized = sanitize_text(raw);
        if !sanitized.is_empty()
            && let Some(hook) = self.raw_hook.as_mut()
        {
            hook(&sanitized);
        }
        self.total_bytes += raw.len();
        if raw.is_empty() {
            return;
        }
        self.saw_data = true;
        self.total_newlines += count_newlines(raw.as_bytes());
        self.mirror_to_artifact(raw.as_bytes());

        if self.max_columns > 0 {
            let capped = self.apply_column_cap(&sanitized);
            self.retain_visible(&capped);
        } else {
            self.retain_visible(&sanitized);
        }
        if self.column_dropped_bytes > 0 {
            self.open_artifact_eager();
        }
    }

    /// 원본 `#applyColumnCap`: 줄마다 `max_columns` 바이트까지만 남기고, 넘는 줄은 `…` 하나로 끝낸다.
    fn apply_column_cap(&mut self, chunk: &str) -> String {
        const ELLIPSIS_BYTES: usize = ELLIPSIS.len();
        let mut out = String::with_capacity(chunk.len());
        let mut rest = chunk;
        loop {
            let (segment, newline) = match rest.find('\n') {
                Some(i) => (rest.get(..i).unwrap_or(""), true),
                None => (rest, false),
            };
            if !segment.is_empty() {
                if self.column_ellipsis_added {
                    self.column_dropped_bytes += segment.len();
                } else {
                    let remaining = self.max_columns.saturating_sub(self.current_line_bytes);
                    if segment.len() <= remaining {
                        out.push_str(segment);
                        self.current_line_bytes += segment.len();
                    } else {
                        let head_room = remaining.saturating_sub(ELLIPSIS_BYTES);
                        let (kept, kept_bytes) = if head_room > 0 { truncate_head_bytes_raw(segment.as_bytes(), head_room) } else { (String::new(), 0) };
                        out.push_str(&kept);
                        out.push_str(ELLIPSIS);
                        self.column_dropped_bytes += segment.len() - kept_bytes;
                        self.column_truncated_lines += 1;
                        self.current_line_bytes += kept_bytes + ELLIPSIS_BYTES;
                        self.column_ellipsis_added = true;
                    }
                }
            }
            if !newline {
                break;
            }
            out.push('\n');
            self.current_line_bytes = 0;
            self.column_ellipsis_added = false;
            rest = rest.get(segment.len() + 1..).unwrap_or("");
        }
        out
    }

    /// 원본 `#retainVisible` + `#pushTail`.
    fn retain_visible(&mut self, visible: &str) {
        if visible.is_empty() {
            return;
        }
        self.processed_bytes += visible.len();
        self.processed_newlines += count_newlines(visible.as_bytes());
        let mut tail_chunk = visible;
        if self.head_limit > 0 && !self.head_retention_disabled && self.head.len() < self.head_limit {
            let room = self.head_limit - self.head.len();
            if visible.len() <= room {
                self.head.push_str(visible);
                return;
            }
            let (slice, bytes) = truncate_head_bytes_raw(visible.as_bytes(), room);
            self.head_retention_disabled = true;
            if bytes > 0 {
                self.head.push_str(&slice);
                tail_chunk = visible.get(slice.len()..).unwrap_or("");
            }
        }
        self.push_tail(tail_chunk);
    }

    /// 원본 `#pushTail`.
    fn push_tail(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if self.tail.len() + chunk.len() <= self.spill_threshold {
            self.tail.push_str(chunk);
            return;
        }
        self.truncated = true;
        if chunk.len() >= self.spill_threshold {
            self.tail = truncate_tail_bytes(chunk, self.spill_threshold).0;
        } else {
            self.tail.push_str(chunk);
            self.tail = truncate_tail_bytes(&self.tail, self.spill_threshold).0;
        }
        self.open_artifact_eager();
    }

    /// 원본 `#capArtifactChunk` + `#enqueueTerminalArtifactChunk`: 지우기 전의 글을 상한 안에서 산출물에 싣는다.
    fn mirror_to_artifact(&mut self, raw: &[u8]) {
        if matches!(self.artifact, ArtifactState::Failed) {
            return;
        }
        let room = ARTIFACT_MAX_BYTES.saturating_sub(self.artifact_bytes);
        let kept: &[u8] = if raw.len() <= room {
            raw
        } else {
            // 글자 중간에서 자르지 않는다(원본 `truncateHeadBytes`).
            let mut cut = room;
            while cut > 0 && raw.get(cut).is_some_and(|b| b & 0xc0 == 0x80) {
                cut -= 1;
            }
            raw.get(..cut).unwrap_or_default()
        };
        self.artifact_truncated_bytes += raw.len() - kept.len();
        if kept.is_empty() {
            return;
        }
        self.artifact_bytes += kept.len();
        let failed = match &mut self.artifact {
            ArtifactState::Pending(buffer) => {
                buffer.extend_from_slice(kept);
                None
            }
            ArtifactState::Open { file, .. } => file.write_all(kept).err(),
            ArtifactState::Failed => None,
        };
        if let Some(error) = failed {
            self.fail_artifact("write", &error.to_string());
        }
    }

    /// 실행 중에 산출물을 열 조건이 맞았다. `publish_at_end`면 `dump`까지 미룬다.
    fn open_artifact_eager(&mut self) {
        if !self.publish_at_end {
            self.open_artifact();
        }
    }

    /// 산출물 파일을 열고 들고 있던 글을 쓴다. 이미 열었거나 둘 곳이 없으면 아무 일도 하지 않는다.
    fn open_artifact(&mut self) {
        let ArtifactState::Pending(buffer) = &self.artifact else { return };
        let Some(dir) = &self.artifacts_dir else { return };
        match artifact::allocate(dir, self.tool_type) {
            Ok((id, mut file)) => match file.write_all(buffer) {
                Ok(()) => self.artifact = ArtifactState::Open { id, file },
                Err(error) => self.fail_artifact("write", &error.to_string()),
            },
            Err(error) => self.fail_artifact("create", &error.to_string()),
        }
    }

    /// 원본 `#recordArtifactFailure`: 첫 실패만 적고(공백을 한 칸으로 줄여 512바이트 안), 더 쓰지 않는다.
    fn fail_artifact(&mut self, phase: &str, message: &str) {
        if self.artifact_failure.is_none() {
            let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
            let normalized = if normalized.is_empty() { "unknown storage error".to_string() } else { normalized };
            self.artifact_failure = Some(truncate_head_bytes_raw(format!("{phase}: {normalized}").as_bytes(), DIAGNOSTIC_MAX_BYTES).0);
        }
        self.artifact = ArtifactState::Failed;
    }

    /// 원본 `OutputSink.replace`(`streaming-output.ts:2054`): minimizer가 출력을 고쳐 쓴 뒤 지금까지 쌓은 글을 이 글로 바꾼다.
    /// 바꾼 뒤에는 이 글이 기준이다: 계수는 글 전체 크기를 따르고, 머리·꼬리 창을 글자 경계에 맞춰 남기며, 이후 `push`는 머리 없이 꼬리에 덧붙는다.
    pub fn replace(&mut self, text: &str) {
        self.carry.clear();
        self.head.clear();
        self.tail.clear();
        if self.head_limit > 0 {
            let (head, _) = truncate_head_bytes_raw(text.as_bytes(), self.head_limit);
            self.tail = text.get(head.len()..).unwrap_or("").to_string();
            self.head = head;
        } else {
            self.tail = text.to_string();
        }
        if self.tail.len() > self.spill_threshold {
            self.tail = truncate_tail_bytes(&self.tail, self.spill_threshold).0;
        }
        self.head_retention_disabled = true;
        self.total_bytes = text.len();
        self.processed_bytes = text.len();
        self.total_newlines = count_newlines(text.as_bytes());
        self.processed_newlines = self.total_newlines;
        self.saw_data = !text.is_empty();
        self.truncated = text.len() > self.head.len() + self.tail.len();
        self.current_line_bytes = 0;
        self.column_ellipsis_added = false;
        self.column_dropped_bytes = 0;
        self.column_truncated_lines = 0;
    }

    /// 원본 `dump(notice)`: 남은 바이트를 풀고 요약을 만든다. `notice`가 있으면 출력 앞에 `[notice]` 줄을 붙인다.
    pub fn dump(mut self, notice: Option<&str>) -> OutputSummary {
        if !self.carry.is_empty() {
            let rest = std::mem::take(&mut self.carry);
            let text = String::from_utf8_lossy(&rest).into_owned();
            self.ingest(&text);
        }
        // 원본 `#shouldPublishTerminalArtifact`: 끝난 때의 잘림(`replace` 뒤 값)으로 정한다.
        if self.publish_at_end && (self.truncated || self.column_dropped_bytes > 0) {
            self.open_artifact();
        }
        if self.artifact_truncated_bytes > 0 {
            self.open_artifact();
            let line = format!("\n[artifact truncated after {} bytes; omitted at least {} bytes]\n", self.artifact_bytes, self.artifact_truncated_bytes);
            let failed = match &mut self.artifact {
                ArtifactState::Open { file, .. } => file.write_all(line.as_bytes()).err(),
                _ => None,
            };
            if let Some(error) = failed {
                self.fail_artifact("write", &error.to_string());
            }
        }
        let artifact_id = match &mut self.artifact {
            ArtifactState::Open { id, file } => match file.flush() {
                Ok(()) => Some(id.clone()),
                Err(error) => {
                    let message = error.to_string();
                    self.fail_artifact("end", &message);
                    None
                }
            },
            _ => None,
        };
        if self.column_dropped_bytes > 0 {
            self.truncated = true;
        }
        let notice_line = notice.map(|n| format!("[{n}]\n")).unwrap_or_default();
        let total_lines = if self.saw_data { self.total_newlines + 1 } else { 0 };
        let processed_total_lines = if self.saw_data { self.processed_newlines + 1 } else { 0 };
        let head_bytes = self.head.len();
        let head_lines = if head_bytes > 0 { count_newlines(self.head.as_bytes()) + usize::from(!self.head.ends_with('\n')) } else { 0 };
        let tail_bytes = self.tail.len();
        let tail_lines = if self.tail.is_empty() { 0 } else { count_newlines(self.tail.as_bytes()) + 1 };
        let mut elided: Option<(usize, usize)> = None;
        let (body, output_bytes, output_lines) = if head_bytes > 0 && self.processed_bytes > head_bytes + tail_bytes {
            // 가운데가 빠졌다: 머리·표지·꼬리(원본 `dump`).
            let elided_bytes = self.processed_bytes.saturating_sub(head_bytes + tail_bytes);
            let elided_lines = processed_total_lines.saturating_sub(head_lines + tail_lines);
            elided = Some((elided_bytes, elided_lines));
            let marker = crate::trunc::format_middle_elision_marker(elided_lines, elided_bytes);
            let head_sep = if self.head.ends_with('\n') { "" } else { "\n" };
            let tail_sep = if self.tail.starts_with('\n') { "" } else { "\n" };
            self.truncated = true;
            (format!("{}{head_sep}{marker}{tail_sep}{}", self.head, self.tail), head_bytes + marker.len() + tail_bytes + head_sep.len() + tail_sep.len(), head_lines + 1 + tail_lines)
        } else if head_bytes > 0 {
            let body = format!("{}{}", self.head, self.tail);
            let lines = if body.is_empty() { 0 } else { count_newlines(body.as_bytes()) + 1 };
            (body, head_bytes + tail_bytes, lines)
        } else {
            (self.tail.clone(), tail_bytes, tail_lines)
        };
        OutputSummary {
            output_lines,
            output_bytes,
            output: format!("{notice_line}{body}"),
            truncated: self.truncated,
            total_lines,
            total_bytes: self.total_bytes,
            elided_bytes: elided.map(|(bytes, _)| bytes),
            elided_lines: elided.map(|(_, lines)| lines),
            column_dropped_bytes: (self.column_dropped_bytes > 0).then_some(self.column_dropped_bytes),
            column_truncated_lines: (self.column_truncated_lines > 0).then_some(self.column_truncated_lines),
            artifact_truncated_bytes: (self.artifact_truncated_bytes > 0).then_some(self.artifact_truncated_bytes),
            artifact_failure_diagnostic: self.artifact_failure,
            artifact_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(dir: &std::path::Path) -> OutputSink {
        OutputSink::new(1024, 768, Some(dir.to_path_buf()), "bash")
    }

    #[test]
    fn 짧은_출력은_그대로이고_산출물을_만들지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = sink(dir.path());
        s.push(b"hello\n");
        s.push("한글\n".as_bytes());
        let d = s.dump(None);
        assert_eq!(d, OutputSummary { output: "hello\n한글\n".into(), total_lines: 3, total_bytes: 13, output_lines: 3, output_bytes: 13, ..Default::default() });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn 출력이_없으면_줄_수는_0이다() {
        let d = OutputSink::new(1024, 768, None, "bash").dump(Some("Command timed out after 1 seconds"));
        assert_eq!((d.output.as_str(), d.total_lines, d.output_lines, d.truncated), ("[Command timed out after 1 seconds]\n", 0, 0, false));
    }

    #[test]
    fn 꼬리_창을_넘기면_끝_1024바이트만_남고_전체는_산출물에_있다() {
        // 원본 실측(`seq 1 5000`): 전체 23893바이트·5001줄, 남은 것 1024바이트·206줄, 줄 중간(`796`)에서 시작.
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=5000).map(|i| format!("{i}\n")).collect();
        let mut s = sink(dir.path());
        for part in body.as_bytes().chunks(4096) {
            s.push(part);
        }
        let d = s.dump(None);
        assert!(d.output.starts_with("796\n4797\n") && d.output.ends_with("4999\n5000\n"), "{}", d.output.get(..40).unwrap_or(""));
        assert_eq!((d.truncated, d.total_lines, d.total_bytes, d.output_lines, d.output_bytes), (true, 5001, 23893, 206, 1024));
        assert_eq!(d.artifact_id.as_deref(), Some("0"));
        assert_eq!(std::fs::read_to_string(dir.path().join("0.bash.log")).unwrap(), body);
    }

    #[test]
    fn 긴_줄은_상한에서_말줄임표로_끝나고_잘린_것으로_친다() {
        // 원본 실측(`head -c 40000 /dev/zero | tr '\0' q`): 765바이트 + `…`, 전체 1줄·40000바이트.
        let dir = tempfile::tempdir().unwrap();
        let mut s = sink(dir.path());
        for _ in 0..40 {
            s.push(&[b'q'; 1000]);
        }
        let d = s.dump(None);
        assert_eq!(d.output, format!("{}…", "q".repeat(765)));
        assert_eq!((d.truncated, d.total_lines, d.total_bytes, d.output_lines, d.output_bytes), (true, 1, 40000, 1, 768));
        assert_eq!((d.column_dropped_bytes, d.column_truncated_lines), (Some(40000 - 765), Some(1)));
        assert_eq!(std::fs::metadata(dir.path().join("0.bash.log")).unwrap().len(), 40000, "산출물에는 자르기 전의 줄이 있어야 한다");
    }

    #[test]
    fn 줄_상한은_줄마다_따로_걸린다() {
        let mut s = OutputSink::new(4096, 10, None, "bash");
        s.push(b"0123456789ABC\nshort\n");
        s.push("가나다라마\n".as_bytes());
        let d = s.dump(None);
        // 10바이트 상한: 7바이트 + `…`(3바이트). 한글은 글자 경계에서 자른다(6바이트 + `…`).
        assert_eq!(d.output, "0123456…\nshort\n가나…\n");
        assert_eq!(d.column_truncated_lines, Some(2));
        assert!(d.truncated && d.artifact_id.is_none(), "산출물 둘 곳이 없으면 id도 없다");
    }

    #[test]
    fn 조각_경계에_걸린_글자는_이어서_푼다() {
        let mut s = OutputSink::new(1024, 768, None, "bash");
        let bytes = "가나".as_bytes();
        s.push(&bytes[..2]);
        s.push(&bytes[2..4]);
        s.push(&bytes[4..]);
        let d = s.dump(None);
        assert_eq!((d.output.as_str(), d.total_bytes), ("가나", 6));
        // 끝까지 완성되지 않은 글자는 대체 문자가 된다.
        let mut s = OutputSink::new(1024, 768, None, "bash");
        s.push(&bytes[..2]);
        assert_eq!(s.dump(None).output, "\u{fffd}");
    }

    #[test]
    fn 제어열은_보이는_글에서만_지우고_통계와_산출물은_그대로다() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = OutputSink::new(8, 768, Some(dir.path().to_path_buf()), "bash");
        s.push(b"\x1b[31mred\x1b[0m\n");
        s.push(b"0123456789\n");
        let d = s.dump(None);
        assert_eq!(d.total_bytes, 24);
        assert_eq!(d.output, "3456789\n");
        assert_eq!(std::fs::read(dir.path().join("0.bash.log")).unwrap(), b"\x1b[31mred\x1b[0m\n0123456789\n");
    }

    #[test]
    fn 산출물을_만들지_못하면_까닭을_남긴다() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("file");
        std::fs::write(&blocked, "x").unwrap();
        let mut s = OutputSink::new(4, 768, Some(blocked.join("sub")), "bash");
        s.push(b"0123456789");
        let d = s.dump(None);
        assert!(d.artifact_id.is_none());
        assert!(d.artifact_failure_diagnostic.as_deref().is_some_and(|m| m.starts_with("create: ")), "{:?}", d.artifact_failure_diagnostic);
    }

    #[test]
    fn 머리_창이_있으면_가운데를_생략_표지로_잇는다() {
        let mut s = OutputSink::new(30, 0, None, "eval").with_head_bytes(20);
        for n in 0..20 {
            s.push(format!("line {n:02}\n").as_bytes());
        }
        let d = s.dump(None);
        assert!(d.output.starts_with("line 00\nline 01\nline\n[… "), "{}", d.output);
        assert!(d.output.contains("\n[… 13 lines elided (110B) …]\nne 16\n"), "{}", d.output);
        assert!(d.output.ends_with("line 19\n"), "{}", d.output);
        assert_eq!(d.total_bytes, 160);
        assert!(d.truncated);
    }

    #[test]
    fn 머리_창_안에_다_들어오면_표지가_없다() {
        let mut s = OutputSink::new(30, 0, None, "eval").with_head_bytes(100);
        s.push(b"abc\ndef\n");
        let d = s.dump(None);
        assert_eq!(d.output, "abc\ndef\n");
        assert!(!d.truncated);
    }

    fn artifact_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).map(|it| it.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn 끝에_내는_싱크는_실행_중에_번호를_잡지_않고_끝날_때_원래_글을_낸다() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = sink(dir.path()).publish_at_end();
        let big = "y\n".repeat(1000);
        s.push(big.as_bytes());
        assert!(artifact_names(dir.path()).is_empty(), "dump 전에는 번호도 파일도 없다");
        let reserved = artifact::save(dir.path(), "minimized-original", "bash").unwrap();
        assert_eq!(reserved, "0", "먼저 저장한 원본 출력이 0번을 받는다");
        let d = s.dump(None);
        assert_eq!(d.artifact_id.as_deref(), Some("1"));
        assert_eq!(std::fs::read_to_string(dir.path().join("1.bash.log")).unwrap(), big);
    }

    #[test]
    fn 끝에_내는_싱크는_replace로_잘림이_풀리면_산출물을_내지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = sink(dir.path()).publish_at_end();
        s.push("z\n".repeat(1000).as_bytes());
        s.replace("short\n");
        let d = s.dump(None);
        assert!(!d.truncated);
        assert!(d.artifact_id.is_none());
        assert_eq!(d.output, "short\n");
        assert!(artifact_names(dir.path()).is_empty());
    }

    #[test]
    fn 기본_싱크는_꼬리_창을_넘는_순간_번호를_잡는다() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = sink(dir.path());
        s.push("w\n".repeat(1000).as_bytes());
        assert!(artifact_names(dir.path()).contains(&"0.bash.log".to_string()), "꼬리 창을 넘자마자 파일이 생긴다");
        let d = s.dump(None);
        assert_eq!(d.artifact_id.as_deref(), Some("0"));
    }
}

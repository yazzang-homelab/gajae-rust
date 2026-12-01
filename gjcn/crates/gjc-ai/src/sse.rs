//! 증분 SSE 파서. 원본 `readSseEvents`(utils/src/stream.ts:420-496) 규칙을 따른다.
//!
//! - 줄 구분은 LF, CRLF, CR. 빈 줄이 이벤트 경계(`gjc_hot::sse_event_end`).
//! - `:`로 시작하는 줄은 주석. 값 앞 공백은 1개만 제거. 여러 `data:`는 `\n`으로 결합.
//! - `event`/`data`/`id` 필드만 해석(`retry` 등은 무시). `event` 또는 `data`가 있어야 이벤트가 된다.
//! - 청크 경계에 UTF-8 문자나 줄바꿈이 걸쳐도 같은 결과(이벤트가 완결된 뒤에만 디코딩한다).
//! - 이벤트 하나의 최대 크기와 스트림 전체 크기에 한도를 둔다.
//! - 이벤트를 이룬 줄(주석 포함)을 `raw`에 남긴다. 주석만 있는 묶음은 이벤트가 되지 않는다.

/// 파싱된 SSE 이벤트.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    /// 이벤트를 이룬 비어 있지 않은 줄(주석 줄 포함, 디코딩한 그대로). 원본 `ServerSentEvent.raw`·SDK의 `chunks`와 같고,
    /// 파싱 실패 진단 문구(`raw=…`, `From chunk: [ … ]`)에만 쓴다.
    pub raw: Vec<String>,
    /// 앞선 묶음 중 이벤트가 되지 못한 것(주석·`id`만 있는 묶음)의 줄. OpenAI SDK `SSEDecoder`는 그런 묶음에서 `chunks`를
    /// 비우지 않으므로 다음 이벤트의 `raw` 앞에 붙는다(`sdk_raw`).
    pub carried: Vec<String>,
}

impl SseEvent {
    /// OpenAI SDK가 보는 `raw`(`chunks`): 이벤트가 되지 못한 앞 묶음의 줄 + 이 이벤트의 줄.
    pub fn sdk_raw(&self) -> Vec<String> {
        self.carried.iter().chain(&self.raw).cloned().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SseError {
    #[error("SSE event exceeds size limit")]
    EventTooLarge,
    #[error("SSE stream exceeds size limit")]
    StreamTooLarge,
}

/// 이벤트 하나의 기본 최대 크기(64 MiB).
pub const DEFAULT_MAX_EVENT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct SseParser {
    buf: Vec<u8>,
    max_event_bytes: usize,
    max_total_bytes: Option<usize>,
    total: usize,
    error: Option<SseError>,
    /// 이벤트가 되지 못한 묶음의 줄(다음 이벤트의 `carried`가 된다).
    orphan: Vec<String>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_EVENT_BYTES, None)
    }

    pub fn with_limits(max_event_bytes: usize, max_total_bytes: Option<usize>) -> Self {
        Self { buf: Vec::new(), max_event_bytes, max_total_bytes, total: 0, error: None, orphan: Vec::new() }
    }

    /// 한도 초과로 파서가 멈췄다면 그 오류. 멈춘 뒤의 입력은 무시된다.
    pub fn error(&self) -> Option<SseError> {
        self.error
    }

    fn halt(&mut self, e: SseError) {
        self.error = Some(e);
        self.buf.clear();
    }

    /// 바이트 청크를 먹이고 완결된 이벤트를 돌려준다.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if self.error.is_some() {
            return out;
        }
        self.total = self.total.saturating_add(chunk.len());
        if let Some(max) = self.max_total_bytes
            && self.total > max {
                self.halt(SseError::StreamTooLarge);
                return out;
            }
        self.buf.extend_from_slice(chunk);
        let mut pos = 0usize;
        let mut err = None;
        loop {
            let rest = self.buf.get(pos..).unwrap_or(&[]);
            match gjc_hot::sse_event_end(rest) {
                Some((body_len, consumed)) => {
                    if body_len > self.max_event_bytes {
                        err = Some(SseError::EventTooLarge);
                        break;
                    }
                    if let Some(ev) = rest.get(..body_len).and_then(|b| parse_block(b, &mut self.orphan)) {
                        out.push(ev);
                    }
                    if consumed == 0 {
                        break;
                    }
                    pos += consumed;
                }
                None => {
                    if rest.len() > self.max_event_bytes {
                        err = Some(SseError::EventTooLarge);
                    }
                    break;
                }
            }
        }
        if let Some(e) = err {
            self.halt(e);
            return out;
        }
        let pos = pos.min(self.buf.len());
        self.buf.drain(..pos);
        out
    }

    /// 스트림이 끝났을 때 호출한다. 빈 줄로 끝나지 않은 마지막 이벤트를 내보낸다.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.error.is_some() || self.buf.is_empty() {
            return Vec::new();
        }
        let buf = std::mem::take(&mut self.buf);
        parse_block(&buf, &mut self.orphan).into_iter().collect()
    }
}

/// 빈 줄을 포함하지 않는 줄 묶음을 이벤트 하나로 해석한다.
/// 이벤트가 되지 못하면 줄을 `orphan`에 쌓고, 되면 쌓인 줄을 `carried`로 넘긴다.
fn parse_block(block: &[u8], orphan: &mut Vec<String>) -> Option<SseEvent> {
    let mut event: Option<String> = None;
    let mut data: Option<String> = None;
    let mut id: Option<String> = None;
    let mut raw: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i <= block.len() {
        let tail = block.get(i..).unwrap_or(&[]);
        let (line, next) = match tail.iter().position(|&b| b == b'\n' || b == b'\r') {
            Some(off) => {
                let mut n = i + off + 1;
                if tail.get(off) == Some(&b'\r') && block.get(n) == Some(&b'\n') {
                    n += 1;
                }
                (tail.get(..off).unwrap_or(&[]), n)
            }
            None => (tail, block.len() + 1),
        };
        i = next;
        if line.is_empty() {
            continue;
        }
        raw.push(String::from_utf8_lossy(line).into_owned());
        if line.first() == Some(&b':') {
            continue;
        }
        let (name, value) = match line.iter().position(|&b| b == b':') {
            Some(c) => {
                let v = line.get(c + 1..).unwrap_or(&[]);
                let v = if v.first() == Some(&b' ') { v.get(1..).unwrap_or(&[]) } else { v };
                (line.get(..c).unwrap_or(&[]), v)
            }
            None => (line, &[][..]),
        };
        match name {
            b"event" => event = Some(String::from_utf8_lossy(value).into_owned()),
            b"data" => {
                let v = String::from_utf8_lossy(value);
                match data.as_mut() {
                    Some(d) => {
                        d.push('\n');
                        d.push_str(&v);
                    }
                    None => data = Some(v.into_owned()),
                }
            }
            b"id" => id = Some(String::from_utf8_lossy(value).into_owned()),
            _ => {}
        }
    }
    if event.is_none() && data.is_none() {
        orphan.extend(raw);
        return None;
    }
    Some(SseEvent { event, data: data.unwrap_or_default(), id, raw, carried: std::mem::take(orphan) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = ": 주석 줄\r\nevent: message_start\r\ndata: {\"a\":\"한글\"}\r\n\r\n\
        data: 첫째\ndata: 둘째\n\n\
        event: ping\rdata:  두칸\r\r\
        data:x\n\n\
        id: 7\nevent: e\n\n\
        data: 마지막";

    fn raw(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| (*l).to_string()).collect()
    }

    fn expected() -> Vec<SseEvent> {
        vec![
            SseEvent { event: Some("message_start".into()), data: "{\"a\":\"한글\"}".into(), id: None, carried: Vec::new(), raw: raw(&[": 주석 줄", "event: message_start", "data: {\"a\":\"한글\"}"]) },
            SseEvent { event: None, data: "첫째\n둘째".into(), id: None, carried: Vec::new(), raw: raw(&["data: 첫째", "data: 둘째"]) },
            SseEvent { event: Some("ping".into()), data: " 두칸".into(), id: None, carried: Vec::new(), raw: raw(&["event: ping", "data:  두칸"]) },
            SseEvent { event: None, data: "x".into(), id: None, carried: Vec::new(), raw: raw(&["data:x"]) },
            SseEvent { event: Some("e".into()), data: String::new(), id: Some("7".into()), carried: Vec::new(), raw: raw(&["id: 7", "event: e"]) },
            SseEvent { event: None, data: "마지막".into(), id: None, carried: Vec::new(), raw: raw(&["data: 마지막"]) },
        ]
    }

    fn run(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(p.push(c));
        }
        out.extend(p.finish());
        out
    }

    #[test]
    fn parses_all_line_endings_and_rules() {
        assert_eq!(run(&[SAMPLE.as_bytes()]), expected());
    }

    #[test]
    fn same_result_for_every_split_point_and_byte_by_byte() {
        let bytes = SAMPLE.as_bytes();
        for cut in 0..=bytes.len() {
            let (a, b) = bytes.split_at(cut);
            assert_eq!(run(&[a, b]), expected(), "분할 위치 {cut}");
        }
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(run(&singles), expected());
        let triples: Vec<&[u8]> = bytes.chunks(3).collect();
        assert_eq!(run(&triples), expected());
    }

    #[test]
    fn crlf_split_between_cr_and_lf_does_not_duplicate_events() {
        let got = run(&[b"data: a\r", b"\n\r", b"\ndata: b\r\n\r\n"]);
        assert_eq!(got.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn event_size_limit_halts_parser() {
        let mut p = SseParser::with_limits(10, None);
        assert!(p.push(b"data: 0123456789abcdef").is_empty());
        assert_eq!(p.error(), Some(SseError::EventTooLarge));
        assert!(p.push(b"\n\n").is_empty(), "멈춘 뒤 입력은 무시");
        let mut p = SseParser::with_limits(1000, Some(5));
        assert!(p.push(b"data: x\n\n").is_empty());
        assert_eq!(p.error(), Some(SseError::StreamTooLarge));
    }

    #[test]
    fn 이벤트가_못_된_묶음의_줄은_다음_이벤트로_넘어간다() {
        let got = run(&[b": ping\n\nid: 3\n\ndata: a\n\ndata: b\n\n"]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].raw, raw(&["data: a"]));
        assert_eq!(got[0].sdk_raw(), raw(&[": ping", "id: 3", "data: a"]));
        assert_eq!(got[1].sdk_raw(), raw(&["data: b"]));
    }

    #[test]
    fn comment_only_and_blank_blocks_yield_nothing() {
        assert!(run(&[b": keep-alive\n\n\n\n:x\n\n"]).is_empty());
    }
}

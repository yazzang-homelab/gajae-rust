//! SSE(text/event-stream) 줄 해석과 응답 읽기 한도. 원본 `utils/src/stream.ts` `readSseJson`과 `runtime-mcp/content-limits.ts`.

use crate::error::McpError;
use serde_json::Value;

pub const MAX_CONTENT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_ERROR_BYTES: usize = 16 * 1024;
pub const MAX_SSE_REQUEST_MESSAGES: usize = 1024;
pub const MAX_SSE_BATCH_MESSAGES: usize = 1024;

/// 바이트 덩어리를 받아 완성된 이벤트의 `data`를 JSON으로 풀어 돌려준다.
pub struct SseParser {
    buf: Vec<u8>,
    data: Vec<String>,
    event_bytes: usize,
    total: usize,
    max_total: Option<usize>,
}

impl SseParser {
    /// `max_total`이 있으면 받은 전체 바이트가 그 한도를 넘을 때 실패한다(요청 하나의 응답 스트림).
    pub fn new(max_total: Option<usize>) -> Self {
        Self { buf: Vec::new(), data: Vec::new(), event_bytes: 0, total: 0, max_total }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Value>, McpError> {
        self.total += chunk.len();
        if self.max_total.is_some_and(|m| self.total > m) {
            return Err(McpError::msg("SSE stream exceeds maximum size"));
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if let Some(v) = self.finish_event()? {
                    out.push(v);
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            if text.starts_with(':') {
                continue;
            }
            let (field, value) = match text.split_once(':') {
                Some((f, v)) => (f.to_string(), v.strip_prefix(' ').unwrap_or(v).to_string()),
                None => (text, String::new()),
            };
            if field == "data" {
                self.event_bytes += value.len();
                if self.event_bytes > MAX_CONTENT_BYTES {
                    return Err(McpError::msg("SSE event exceeds maximum size"));
                }
                self.data.push(value);
            }
        }
        if self.buf.len() > MAX_CONTENT_BYTES {
            return Err(McpError::msg("SSE event exceeds maximum size"));
        }
        Ok(out)
    }

    /// 스트림이 끝났을 때 남은 이벤트를 비운다.
    pub fn finish(&mut self) -> Result<Option<Value>, McpError> {
        self.finish_event()
    }

    fn finish_event(&mut self) -> Result<Option<Value>, McpError> {
        self.event_bytes = 0;
        if self.data.is_empty() {
            return Ok(None);
        }
        let joined = self.data.join("\n");
        self.data.clear();
        // 깨진 JSON 이벤트는 건너뛴다(`readSseJson`).
        Ok(serde_json::from_str::<Value>(&joined).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 이벤트를_나눠_받아도_합쳐서_해석한다() {
        let mut p = SseParser::new(None);
        assert!(p.push(b"event: message\ndata: {\"a\":").unwrap().is_empty());
        let out = p.push(b"1}\r\n\r\n: comment\ndata: [1]\n\n").unwrap();
        assert_eq!(out, vec![serde_json::json!({"a": 1}), serde_json::json!([1])]);
    }

    #[test]
    fn 전체_한도를_넘으면_실패한다() {
        let mut p = SseParser::new(Some(4));
        assert!(p.push(b"data: 12345").is_err());
    }
}

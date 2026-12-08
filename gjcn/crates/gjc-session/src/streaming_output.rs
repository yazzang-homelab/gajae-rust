//! Streaming output tail buffer and O(log N) chunk accumulator.
//!
//! 1:1 Rust port of the amortized `TailChunkQueue`, `TailBuffer`,
//! `BoundedChunkAccumulator`, and UTF-8 boundary-safe byte truncation helpers
//! from upstream `packages/coding-agent/src/session/streaming-output.ts` (#8240).

/// Result from byte-level truncation helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteTruncationResult {
    pub text: String,
    pub bytes: usize,
}

/// Advance past UTF-8 continuation bytes (`10xxxxxx`) to a leading byte.
fn find_utf8_boundary_forward(buf: &[u8], pos: usize) -> usize {
    let mut i = pos.min(buf.len());
    while i < buf.len() && (buf[i] & 0xc0) == 0x80 {
        i += 1;
    }
    i
}

/// Retreat past UTF-8 continuation bytes (`10xxxxxx`) to land on a leading byte.
fn find_utf8_boundary_backward(buf: &[u8], cut: usize) -> usize {
    let mut i = cut.min(buf.len());
    if i >= buf.len() {
        return buf.len();
    }
    while i > 0 && (buf[i] & 0xc0) == 0x80 {
        i -= 1;
    }
    i
}

/// Truncate a UTF-8 string to fit within `max_bytes`, keeping the tail.
/// Respects UTF-8 multi-byte character boundaries.
pub fn truncate_tail_bytes(data: &str, max_bytes: usize) -> ByteTruncationResult {
    if max_bytes == 0 || data.is_empty() {
        return ByteTruncationResult { text: String::new(), bytes: 0 };
    }
    let buf = data.as_bytes();
    if buf.len() <= max_bytes {
        return ByteTruncationResult { text: data.to_string(), bytes: buf.len() };
    }
    let start_at = buf.len() - max_bytes;
    let start = find_utf8_boundary_forward(buf, start_at);
    let slice = &data[start..];
    ByteTruncationResult { text: slice.to_string(), bytes: slice.len() }
}

/// Truncate a UTF-8 string to fit within `max_bytes`, keeping the head.
/// Respects UTF-8 multi-byte character boundaries.
pub fn truncate_head_bytes(data: &str, max_bytes: usize) -> ByteTruncationResult {
    if max_bytes == 0 || data.is_empty() {
        return ByteTruncationResult { text: String::new(), bytes: 0 };
    }
    let buf = data.as_bytes();
    if buf.len() <= max_bytes {
        return ByteTruncationResult { text: data.to_string(), bytes: buf.len() };
    }
    let end = find_utf8_boundary_backward(buf, max_bytes);
    if end == 0 {
        return ByteTruncationResult { text: String::new(), bytes: 0 };
    }
    let slice = &data[..end];
    ByteTruncationResult { text: slice.to_string(), bytes: slice.len() }
}

/// Amortized chunk queue backing [`TailBuffer`] (#8240).
///
/// Keeps a logical `head` index instead of shifting chunks on every drop and
/// compacts only when `head >= 32 && head * 2 >= len`, avoiding quadratic
/// prefix-concatenation and array-shift overhead under streaming output.
#[derive(Debug, Default, Clone)]
pub struct TailChunkQueue {
    chunks: Vec<String>,
    chunk_bytes: Vec<usize>,
    head: usize,
    total_bytes: usize,
    cached_text: Option<String>,
}

impl TailChunkQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.chunk_bytes.clear();
        self.head = 0;
        self.total_bytes = 0;
        self.cached_text = None;
    }

    pub fn set_single(&mut self, text: String) {
        let bytes = text.len();
        if bytes == 0 {
            self.clear();
            return;
        }
        self.chunks.clear();
        self.chunk_bytes.clear();
        self.chunks.push(text);
        self.chunk_bytes.push(bytes);
        self.head = 0;
        self.total_bytes = bytes;
        self.cached_text = None;
    }

    pub fn push(&mut self, text: &str) {
        let bytes = text.len();
        if bytes == 0 {
            return;
        }
        self.cached_text = None;
        self.chunks.push(text.to_string());
        self.chunk_bytes.push(bytes);
        self.total_bytes += bytes;
    }

    pub fn replace_with_dominant(&mut self, text: &str, budget: usize) {
        if budget == 0 {
            self.clear();
            return;
        }
        if text.len() <= budget.saturating_mul(2) {
            self.set_single(text.to_string());
            return;
        }
        let trimmed = truncate_tail_bytes(text, budget);
        self.set_single(trimmed.text);
    }

    pub fn amortize_to(&mut self, budget: usize) {
        if budget == 0 {
            self.clear();
            return;
        }
        let limit = budget.saturating_mul(2);
        if self.total_bytes <= limit {
            return;
        }
        self.drop_whole_leading_chunks(budget);
        if self.total_bytes > limit {
            self.trim_to(budget);
        }
    }

    pub fn trim_to(&mut self, max_bytes: usize) {
        if max_bytes == 0 {
            self.clear();
            return;
        }
        if self.total_bytes <= max_bytes {
            return;
        }

        self.drop_whole_leading_chunks(max_bytes);

        if self.head < self.chunks.len() && self.total_bytes > max_bytes {
            let head_bytes = self.chunk_bytes[self.head];
            let suffix_bytes = self.total_bytes - head_bytes;
            let budget = max_bytes.saturating_sub(suffix_bytes);
            let trimmed = truncate_tail_bytes(&self.chunks[self.head], budget);
            self.cached_text = None;
            if trimmed.bytes == 0 {
                self.chunks[self.head].clear();
                self.head += 1;
                self.total_bytes = suffix_bytes;
            } else {
                self.chunks[self.head] = trimmed.text;
                self.chunk_bytes[self.head] = trimmed.bytes;
                self.total_bytes = suffix_bytes + trimmed.bytes;
            }
            self.compact();
        }
    }

    pub fn join(&mut self, collapse: bool) -> String {
        let len = self.chunks.len();
        if self.head >= len {
            return String::new();
        }
        if self.head == len - 1 {
            return self.chunks[self.head].clone();
        }
        if let Some(cached) = &self.cached_text {
            return cached.clone();
        }
        let mut joined = String::with_capacity(self.total_bytes);
        for chunk in &self.chunks[self.head..] {
            joined.push_str(chunk);
        }
        if collapse {
            self.set_single(joined.clone());
        }
        self.cached_text = Some(joined.clone());
        joined
    }

    fn drop_whole_leading_chunks(&mut self, target_bytes: usize) {
        let len = self.chunks.len();
        let mut head = self.head;
        let mut total = self.total_bytes;
        if head >= len || total.saturating_sub(self.chunk_bytes[head]) < target_bytes {
            return;
        }
        self.cached_text = None;
        while head < len && total.saturating_sub(self.chunk_bytes[head]) >= target_bytes {
            total -= self.chunk_bytes[head];
            self.chunks[head] = String::new();
            head += 1;
        }
        self.head = head;
        self.total_bytes = total;
        self.compact();
    }

    fn compact(&mut self) {
        let len = self.chunks.len();
        if self.head >= len {
            self.chunks.clear();
            self.chunk_bytes.clear();
            self.head = 0;
            return;
        }
        if self.head >= 32 && self.head * 2 >= len {
            self.chunks.drain(..self.head);
            self.chunk_bytes.drain(..self.head);
            self.head = 0;
        }
    }
}

/// Rolling UTF-8 tail buffer with amortized O(1) appends (#8240).
#[derive(Debug, Clone)]
pub struct TailBuffer {
    max_bytes: usize,
    tail: TailChunkQueue,
}

impl TailBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self { max_bytes, tail: TailChunkQueue::new() }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let max = self.max_bytes;
        if max == 0 {
            self.tail.clear();
            return;
        }
        let n = text.len();
        if n >= max {
            self.tail.replace_with_dominant(text, max);
            return;
        }
        self.tail.push(text);
        self.tail.amortize_to(max);
    }

    pub fn text(&mut self) -> String {
        self.tail.trim_to(self.max_bytes);
        self.tail.join(false)
    }

    pub fn bytes(&mut self) -> usize {
        self.tail.trim_to(self.max_bytes);
        self.tail.total_bytes()
    }

    pub fn clear(&mut self) {
        self.tail.clear();
    }
}

const ARTIFACT_BATCH_LIMIT: usize = 64;

/// Accumulates string chunks in chronological order while keeping retained
/// fragment count bounded to O(log N) via binary-carry compaction.
#[derive(Debug, Default, Clone)]
pub struct BoundedChunkAccumulator {
    batch: Vec<String>,
    blocks: Vec<Option<String>>,
}

impl BoundedChunkAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.batch.push(chunk.to_string());
        if self.batch.len() < ARTIFACT_BATCH_LIMIT {
            return;
        }
        let mut merged = self.batch.concat();
        self.batch.clear();
        let mut level = 0usize;
        while level < self.blocks.len() && self.blocks[level].is_some() {
            let prev = self.blocks[level].take().unwrap();
            let mut combined = String::with_capacity(prev.len() + merged.len());
            combined.push_str(&prev);
            combined.push_str(&merged);
            merged = combined;
            level += 1;
        }
        if level == self.blocks.len() {
            self.blocks.push(Some(merged));
        } else {
            self.blocks[level] = Some(merged);
        }
    }

    pub fn retained_chunk_count(&self) -> usize {
        self.blocks.iter().filter(|b| b.is_some()).count() + self.batch.len()
    }

    pub fn consume(&mut self) -> String {
        let mut total = self.batch.iter().map(String::len).sum::<usize>();
        for block in self.blocks.iter().flatten() {
            total += block.len();
        }
        let mut out = String::with_capacity(total);
        for block in self.blocks.iter_mut().rev() {
            if let Some(b) = block.take() {
                out.push_str(&b);
            }
        }
        self.blocks.clear();
        for chunk in self.batch.drain(..) {
            out.push_str(&chunk);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_tail_and_head_respect_utf8_boundaries() {
        // Each Korean Hangul char is 3 bytes in UTF-8: "가나다" = 9 bytes.
        let s = "가나다";
        let tail = truncate_tail_bytes(s, 5);
        assert_eq!(tail.text, "다");
        assert_eq!(tail.bytes, 3);

        let tail6 = truncate_tail_bytes(s, 6);
        assert_eq!(tail6.text, "나다");
        assert_eq!(tail6.bytes, 6);

        let head = truncate_head_bytes(s, 5);
        assert_eq!(head.text, "가");
        assert_eq!(head.bytes, 3);

        let head2 = truncate_head_bytes(s, 2);
        assert_eq!(head2.text, "");
        assert_eq!(head2.bytes, 0);
    }

    #[test]
    fn tail_buffer_amortizes_many_small_chunks_and_trims_accurately() {
        let mut buf = TailBuffer::new(32);
        for i in 0..500u32 {
            buf.append(&format!("{i:04}-"));
        }
        let text = buf.text();
        assert!(text.len() <= 32);
        assert!(text.ends_with("0499-"), "got {text:?}");
        assert_eq!(buf.bytes(), text.len());
    }

    #[test]
    fn tail_buffer_dominant_chunk_replaces_history() {
        let mut buf = TailBuffer::new(10);
        buf.append("old-stuff");
        buf.append("0123456789abcdefghij");
        assert_eq!(buf.text(), "abcdefghij");
        assert_eq!(buf.bytes(), 10);
    }

    #[test]
    fn bounded_chunk_accumulator_preserves_order_with_log_n_fragments() {
        let mut acc = BoundedChunkAccumulator::new();
        let mut expected = String::new();
        for i in 0..1000u32 {
            let part = format!("[{i}]");
            expected.push_str(&part);
            acc.push(&part);
        }
        assert!(acc.retained_chunk_count() < 80, "retained={}", acc.retained_chunk_count());
        assert_eq!(acc.consume(), expected);
        assert_eq!(acc.retained_chunk_count(), 0);
    }
}

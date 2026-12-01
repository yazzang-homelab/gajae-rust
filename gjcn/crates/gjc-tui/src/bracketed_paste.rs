//! 붙여넣기 괄호 처리(원본 `packages/tui/src/bracketed-paste.ts`): 쪼개진 표지를 한 바이트도 잃지 않고 이어 붙인다.

const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

pub const BRACKETED_PASTE_FRAME_TIMEOUT_MS: u64 = 1_000;
pub const BRACKETED_PASTE_FRAME_MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteResult {
    NotHandled,
    Handled { leading: String, paste_content: Option<String>, remaining: String },
}

fn handled(leading: String, remaining: String) -> PasteResult {
    PasteResult::Handled { leading, paste_content: None, remaining }
}

/// 값 끝에 걸친 `PASTE_START` 앞부분의 길이(없으면 0).
fn partial_start_suffix_length(value: &str) -> usize {
    let max = value.len().min(PASTE_START.len() - 1);
    (1..=max).rev().find(|&len| value.ends_with(&PASTE_START[..len])).unwrap_or(0)
}

#[derive(Default)]
pub struct BracketedPasteHandler {
    buffer: String,
    leading: String,
    active: bool,
    pending_since: Option<u64>,
}

impl BracketedPasteHandler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_pending_frame(&self) -> bool {
        self.active || !self.buffer.is_empty() || !self.leading.is_empty()
    }

    fn reset(&mut self) {
        self.buffer.clear();
        self.leading.clear();
        self.active = false;
        self.pending_since = None;
    }

    fn flush_buffered(&mut self) -> String {
        let buffered = if self.active {
            format!("{}{PASTE_START}{}", self.leading, self.buffer)
        } else {
            format!("{}{}", self.leading, self.buffer)
        };
        self.reset();
        buffered
    }

    fn flush_active(&mut self, remaining: String) -> PasteResult {
        let leading = std::mem::take(&mut self.leading);
        let paste_content = std::mem::take(&mut self.buffer);
        self.reset();
        PasteResult::Handled { leading, paste_content: Some(paste_content), remaining }
    }

    /// 한 조각을 먹인다. `now`는 ms 단위 시각이다.
    pub fn process(&mut self, data: &str, now: u64) -> PasteResult {
        if self.has_pending_frame()
            && self.pending_since.is_some_and(|since| now.saturating_sub(since) >= BRACKETED_PASTE_FRAME_TIMEOUT_MS)
        {
            return if self.active {
                self.flush_active(data.to_string())
            } else {
                handled(format!("{}{data}", self.flush_buffered()), String::new())
            };
        }
        if self.has_pending_frame() && data == "\x1b" {
            return if self.active {
                self.flush_active(data.to_string())
            } else {
                handled(format!("{}{data}", self.flush_buffered()), String::new())
            };
        }

        if !self.active {
            let had_buffered_input = self.has_pending_frame();
            let combined = format!("{}{data}", self.buffer);
            self.buffer.clear();
            let Some(start) = combined.find(PASTE_START) else {
                let partial = partial_start_suffix_length(&combined);
                if partial > 0 {
                    let split = combined.len() - partial;
                    let next_leading = format!("{}{}", self.leading, &combined[..split]);
                    let next_buffer = combined[split..].to_string();
                    if next_leading.len() + next_buffer.len() > BRACKETED_PASTE_FRAME_MAX_BYTES {
                        self.reset();
                        return handled(format!("{next_leading}{next_buffer}"), String::new());
                    }
                    self.leading = next_leading;
                    self.buffer = next_buffer;
                    self.pending_since.get_or_insert(now);
                    return handled(String::new(), String::new());
                }
                if had_buffered_input || !self.leading.is_empty() {
                    let leading = format!("{}{combined}", self.leading);
                    self.reset();
                    return handled(leading, String::new());
                }
                return PasteResult::NotHandled;
            };
            self.leading.push_str(&combined[..start]);
            self.buffer = combined[start + PASTE_START.len()..].to_string();
            self.active = true;
            self.pending_since.get_or_insert(now);
        } else {
            self.buffer.push_str(data);
        }

        let Some(end) = self.buffer.find(PASTE_END) else {
            if self.leading.len() + PASTE_START.len() + self.buffer.len() > BRACKETED_PASTE_FRAME_MAX_BYTES {
                return self.flush_active(String::new());
            }
            return handled(String::new(), String::new());
        };
        let leading = std::mem::take(&mut self.leading);
        let paste_content = self.buffer[..end].to_string();
        let remaining = self.buffer[end + PASTE_END.len()..].to_string();
        self.reset();
        PasteResult::Handled { leading, paste_content: Some(paste_content), remaining }
    }
}

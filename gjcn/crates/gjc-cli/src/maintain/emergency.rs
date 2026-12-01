//! 원본 F6 비상 압축 바닥(`compaction.ts`의 `emergencyCompactionReason`·`resolveEmergencyCompactionLimits`,
//! `agent-session.ts`의 `#defaultResourceSample`). 사용자가 끌 수 없고, 평소 사용보다 훨씬 위에 있다.

use gjc_core::{AssistantContent, Message, UserContent, UserContentBlock};
use gjc_session::SessionManager;

const MAX_HEAP_FLOOR_BYTES: u64 = 1_536 * 1024 * 1024;
const RETAINED_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
const TUI_CHAT_CHILDREN: usize = 1000;
const TRANSCRIPT_FILE_BYTES: u64 = 48 * 1024 * 1024;

/// 원본 `EmergencyCompactionSample`. 원본의 JS 힙(`heapUsed`) 자리에 프로세스 상주 메모리를 둔다.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Sample {
    pub heap_used_bytes: u64,
    /// 대화 메시지의 글·데이터 길이(원본 JS 문자열 `length`, UTF-16 단위).
    pub provider_bytes: u64,
    pub message_count: usize,
    pub image_bytes: u64,
    /// 물질화 캐시·화면 렌더 캐시 바이트. 이 구현에는 그 캐시가 없다.
    pub retained_memory_bytes: u64,
    pub tui_chat_children: usize,
    pub transcript_file_bytes: u64,
}

/// 원본 `EmergencyCompactionLimits`.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub heap_used_bytes: u64,
    pub provider_bytes: u64,
    pub message_count: usize,
    pub image_bytes: u64,
}

impl Limits {
    /// 원본 `resolveEmergencyCompactionLimits(os.totalmem())`: 힙 바닥은 1.5GiB와 전체 메모리 절반 가운데 작은 쪽이다.
    /// 전체 메모리를 모르면 1.5GiB로 둔다.
    pub fn resolve() -> Self {
        Self::for_total_memory(total_memory_bytes())
    }

    pub fn for_total_memory(total: Option<u64>) -> Self {
        Limits {
            heap_used_bytes: total.filter(|t| *t > 0).map_or(MAX_HEAP_FLOOR_BYTES, |t| MAX_HEAP_FLOOR_BYTES.min(t / 2)),
            provider_bytes: 24 * 1024 * 1024,
            message_count: 4000,
            image_bytes: 64 * 1024 * 1024,
        }
    }
}

/// 원본 `CompactionTriggerReason`의 비상 갈래.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Heap,
    RetainedMemory,
    TranscriptFile,
    ProviderBytes,
    ImageBytes,
    MessageCount,
}

/// 원본 `emergencyCompactionReason`: 넘은 첫 바닥(힙 > 보유 메모리 > 기록 파일 > 제공자 바이트 > 이미지 바이트 > 메시지 수).
pub fn reason(sample: &Sample, limits: &Limits) -> Option<Trigger> {
    if sample.heap_used_bytes > limits.heap_used_bytes {
        return Some(Trigger::Heap);
    }
    if sample.retained_memory_bytes >= RETAINED_MEMORY_BYTES || sample.tui_chat_children >= TUI_CHAT_CHILDREN {
        return Some(Trigger::RetainedMemory);
    }
    if sample.transcript_file_bytes > TRANSCRIPT_FILE_BYTES {
        return Some(Trigger::TranscriptFile);
    }
    if sample.provider_bytes > limits.provider_bytes {
        return Some(Trigger::ProviderBytes);
    }
    if sample.image_bytes > limits.image_bytes {
        return Some(Trigger::ImageBytes);
    }
    if sample.message_count > limits.message_count {
        return Some(Trigger::MessageCount);
    }
    None
}

/// 원본 `#defaultResourceSample`: 지금 대화(`state.messages`)의 글(`text`)·데이터(`data`) 길이를 더하고, 데이터는 이미지 바이트에도
/// 더한다. 기록 파일 크기는 디스크의 세션 파일 크기다(메모리 세션이면 0).
pub fn sample(context: &[Message], session: &SessionManager) -> Sample {
    let mut provider_bytes = 0u64;
    let mut image_bytes = 0u64;
    let blocks = |blocks: &[UserContentBlock], provider: &mut u64, image: &mut u64| {
        for block in blocks {
            match block {
                UserContentBlock::Text(t) => *provider += js_len(&t.text),
                UserContentBlock::Image(i) => {
                    let n = js_len(&i.data);
                    *image += n;
                    *provider += n;
                }
            }
        }
    };
    for message in context {
        match message {
            Message::User(gjc_core::UserMessage { content, .. }) | Message::Developer(gjc_core::DeveloperMessage { content, .. }) => match content {
                UserContent::Text(t) => provider_bytes += js_len(t),
                UserContent::Blocks(b) => blocks(b, &mut provider_bytes, &mut image_bytes),
            },
            Message::ToolResult(r) => blocks(&r.content, &mut provider_bytes, &mut image_bytes),
            Message::Assistant(a) => {
                for block in &a.content {
                    match block {
                        AssistantContent::Text(t) => provider_bytes += js_len(&t.text),
                        AssistantContent::RedactedThinking { data } => {
                            let n = js_len(data);
                            image_bytes += n;
                            provider_bytes += n;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let transcript_file_bytes = if session.is_memory() { 0 } else { std::fs::metadata(session.file()).map_or(0, |m| m.len()) };
    Sample {
        heap_used_bytes: resident_bytes().unwrap_or(0),
        provider_bytes,
        message_count: context.len(),
        image_bytes,
        retained_memory_bytes: 0,
        tui_chat_children: 0,
        transcript_file_bytes,
    }
}

/// 원본 JS 문자열 `length`(UTF-16 단위).
fn js_len(s: &str) -> u64 {
    s.chars().map(|c| c.len_utf16() as u64).sum()
}

/// 이 프로세스의 상주 메모리(`/proc/self/statm`의 둘째 값 × 쪽 크기).
fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf는 인자만 읽는다.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (page > 0).then(|| pages * page as u64)
}

/// 전체 물리 메모리(`/proc/meminfo`의 `MemTotal`).
fn total_memory_bytes() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 넘은_첫_바닥을_원본_순서로_고른다() {
        let limits = Limits::for_total_memory(Some(64 * 1024 * 1024 * 1024));
        let base = Sample::default();
        assert_eq!(reason(&base, &limits), None);
        let over = Sample { provider_bytes: 24 * 1024 * 1024 + 1, message_count: 4001, ..base.clone() };
        assert_eq!(reason(&over, &limits), Some(Trigger::ProviderBytes));
        let at = Sample { provider_bytes: 24 * 1024 * 1024, message_count: 4000, image_bytes: 64 * 1024 * 1024, ..base.clone() };
        assert_eq!(reason(&at, &limits), None, "제공자·이미지 바이트와 메시지 수는 넘어야 걸린다");
        let children = Sample { tui_chat_children: 1000, transcript_file_bytes: 48 * 1024 * 1024 + 1, ..base.clone() };
        assert_eq!(reason(&children, &limits), Some(Trigger::RetainedMemory), "대화 칸 수는 같아도 걸리고 기록 파일보다 앞선다");
        let transcript = Sample { transcript_file_bytes: 48 * 1024 * 1024 + 1, image_bytes: u64::MAX, ..base.clone() };
        assert_eq!(reason(&transcript, &limits), Some(Trigger::TranscriptFile));
        let heap = Sample { heap_used_bytes: 1_536 * 1024 * 1024 + 1, tui_chat_children: 5000, ..base };
        assert_eq!(reason(&heap, &limits), Some(Trigger::Heap));
    }

    #[test]
    fn 힙_바닥은_전체_메모리_절반을_넘지_않는다() {
        assert_eq!(Limits::for_total_memory(Some(2 * 1024 * 1024 * 1024)).heap_used_bytes, 1024 * 1024 * 1024);
        assert_eq!(Limits::for_total_memory(Some(64 * 1024 * 1024 * 1024)).heap_used_bytes, MAX_HEAP_FLOOR_BYTES);
        assert_eq!(Limits::for_total_memory(None).heap_used_bytes, MAX_HEAP_FLOOR_BYTES);
        assert_eq!(Limits::for_total_memory(Some(0)).heap_used_bytes, MAX_HEAP_FLOOR_BYTES);
    }

    #[test]
    fn 글과_데이터_길이를_utf16_단위로_센다() {
        let dir = tempfile::tempdir().unwrap();
        // 아직 디스크에 쓰지 않은 세션: 기록 파일 크기는 0이다.
        let session = SessionManager::create_in(dir.path(), dir.path());
        let image = UserContentBlock::Image(gjc_core::ImageContent { data: "abcd".into(), mime_type: "image/png".into() });
        let context = vec![Message::user_text("가나"), Message::User(gjc_core::UserMessage { provider_payload: None, content: UserContent::Blocks(vec![UserContentBlock::text("😀"), image]), synthetic: None, custom: None, attribution: None, timestamp: 0 })];
        let s = sample(&context, &session);
        assert_eq!((s.provider_bytes, s.image_bytes, s.message_count, s.transcript_file_bytes), (2 + 2 + 4, 4, 2, 0));
    }
}

//! 대기열 창(원본 `components/queue-pane.ts`의 `QueuePaneComponent`, `app.queue.togglePane`이 오버레이로 띄운다).
//! 대기 메시지 선택기와 키 처리·목록이 같고 제목(`Message queue`)과 닫기 낱말(`close`)만 다르다.

use super::queued_message_selector::{QueuedMessageEditEntry, QueuedMessageSelector, QueuedMessageSelectorOptions};

/// 원본 `new QueuePaneComponent(entries, options)`.
pub fn queue_pane(entries: Vec<QueuedMessageEditEntry>, opts: QueuedMessageSelectorOptions) -> QueuedMessageSelector {
    QueuedMessageSelector::with_labels(entries, opts, "Message queue", "close", "QueuePaneComponent")
}

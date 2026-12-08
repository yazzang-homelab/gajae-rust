//! 대기 메시지 선택·편집·순서 바꾸기(원본 `controllers/input-controller.ts`의 `handleDequeue`·`#showQueuedMessageSelector`·
//! `#restoreQueuedMessageToEditor`·`#deleteQueuedMessage`·`#moveQueuedMessage`, 선택기는 `components/queued-message-selector.ts`).
//!
//! 압축 중 대기(`compactionQueuedMessages`, 원본 `ui-helpers.ts`의 `queueCompactionMessage`)도 같은 목록에 앞서 서고(id `compaction:<위치>`),
//! `app.queue.togglePane`(원본 `toggleQueuePane`·`#showQueuePane`)은 같은 키로 대기열 창 오버레이를 띄우고 내린다.
//! 창은 세션 줄 항목만 보인다(원본 `getQueuedMessageEntries`: 압축 대기 항목은 창에 없다).

use gjc_tui::component::{ComponentRef, component_ref};
use gjc_tui::overlay::{OverlayAnchor, OverlayMargin, OverlayOptions, SizeValue};
use gjc_ui::components::queue_pane::queue_pane;
use gjc_ui::components::queued_message_selector::{QueuedMessageEditEntry, QueuedMessageSelector, QueuedMessageSelectorOptions};

use super::app::{CompactionQueued, lock};
use super::driver::App;
use super::panels::key;
use super::selector::SelectorEvent;

/// 선택기가 지움·옮김을 알리는 `Preview` 꼬리표(처리기가 풀어 쓴다). id에 `:`가 있어 id를 맨 뒤에 둔다.
const DELETE_TAG: &str = "delete";
const MOVE_TAG: &str = "move";
/// 압축 대기 항목 id의 앞머리(원본 `#compactionQueuedMessageId`).
const COMPACTION_PREFIX: &str = "compaction:";

impl App {
    /// 줄에 선 항목(원본 `#getEditableQueuedMessages`): 압축 대기 항목이 먼저, 그다음 steer, 그다음 follow-up.
    pub(super) fn editable_queued(&self) -> Vec<QueuedMessageEditEntry> {
        let compaction = self.shared.compaction_queue.borrow().iter().enumerate().map(|(i, e)| QueuedMessageEditEntry { id: format!("{COMPACTION_PREFIX}{i}"), text: e.text.clone(), label: (if e.steer { "Steer" } else { "Queued" }).to_string() }).collect::<Vec<_>>();
        compaction.into_iter().chain(self.session_queue_entries()).collect()
    }

    /// 세션 줄의 목록 항목(원본 `session.getQueuedMessageEntries()`).
    fn session_queue_entries(&self) -> Vec<QueuedMessageEditEntry> {
        lock(&self.shared.queues).edit_entries().into_iter().map(|(id, text, label)| QueuedMessageEditEntry { id, text, label: label.to_string() }).collect()
    }

    /// 원본 `#removeQueuedMessageForEditing`: `compaction:<위치>`면 압축 대기열에서, 아니면 세션 줄에서 뺀다.
    fn remove_queued_for_editing(&self, id: &str) -> Option<String> {
        if let Some(rest) = id.strip_prefix(COMPACTION_PREFIX) {
            let index = rest.parse::<usize>().ok()?;
            let mut q = self.shared.compaction_queue.borrow_mut();
            return (index < q.len()).then(|| q.remove(index).text);
        }
        lock(&self.shared.queues).remove_by_id(id).map(|i| i.text)
    }

    fn status(&self, message: &str) {
        self.shared.chat.borrow_mut().show_status(message);
    }

    /// 원본 `#restoreQueuedMessageToEditor`: 항목을 줄에서 빼 입력창 글로 바꾼다. 돌려주는 값은 되돌린 수(0이면 이미 없다).
    fn restore_queued_to_editor(&mut self, id: &str) -> usize {
        let text = self.remove_queued_for_editing(id).filter(|t| !t.is_empty());
        let Some(text) = text else {
            self.shared.update_pending();
            return 0;
        };
        // #8065: restored queued text does not carry original binary attachments; invalidate
        // any stale pending_images and warn if the restored text references `[image N]`.
        self.invalidate_images_for_restored_text(&text);
        self.editor.borrow_mut().inner.set_text(&text);
        self.shared.update_pending();
        1
    }

    /// 원본 `#deleteQueuedMessage`.
    fn delete_queued(&mut self, id: &str) -> bool {
        let text = self.remove_queued_for_editing(id).filter(|t| !t.is_empty());
        self.shared.update_pending();
        text.is_some()
    }

    /// 원본 `#moveQueuedMessage`.
    fn move_queued_message(&mut self, id: &str, up: bool) -> bool {
        let moved = match id.strip_prefix(COMPACTION_PREFIX).map(str::parse::<usize>) {
            // 압축 대기열의 이웃과 자리를 바꾼다(모드와 상관없이 목록 순서 그대로).
            Some(Ok(index)) => {
                let mut q = self.shared.compaction_queue.borrow_mut();
                let target = if up { index.checked_sub(1) } else { Some(index + 1) };
                match target.filter(|t| index < q.len() && *t < q.len()) {
                    Some(t) => {
                        q.swap(index, t);
                        true
                    }
                    None => false,
                }
            }
            Some(Err(_)) => false,
            None => lock(&self.shared.queues).move_by_id(id, up),
        };
        if moved {
            self.shared.update_pending();
        }
        moved
    }

    fn restore_status(&self, restored: usize) {
        self.status(if restored == 0 { "Queued message is no longer available" } else { "Restored queued message to editor" });
    }

    /// 원본 `handleDequeue`: 하나면 바로 입력창으로, 둘 이상이면 선택기를 연다(처음 고른 것은 가장 나중에 선 항목).
    pub(super) fn handle_dequeue(&mut self) {
        let entries = self.editable_queued();
        match entries.len() {
            0 => {
                self.shared.update_pending();
                self.status("No queued messages to restore");
            }
            1 => {
                let restored = self.restore_queued_to_editor(&entries[0].id);
                self.restore_status(restored);
            }
            _ => {
                let at = newest_index(&entries);
                self.show_queue_selector(entries, at);
            }
        }
    }

    /// 원본 `queueCompactionMessage`: 압축 중 입력을 압축 대기열에 쌓고 입력창을 비운다.
    pub(super) fn queue_compaction_message(&mut self, text: String, steer: bool) {
        self.shared.compaction_queue.borrow_mut().push(CompactionQueued { text: text.clone(), steer });
        let mut editor = self.editor.borrow_mut();
        editor.inner.add_to_history(&text);
        editor.inner.set_text("");
        drop(editor);
        self.shared.update_pending();
        self.status("Queued message for after compaction");
    }

    /// 원본 `toggleQueuePane`: 창이 떠 있으면 내리고, 없으면 연다.
    pub(super) fn toggle_queue_pane(&mut self) {
        if self.queue_pane.is_some() {
            self.close_queue_pane();
            return;
        }
        self.show_queue_pane(0);
    }

    fn close_queue_pane(&mut self) {
        if let Some(id) = self.queue_pane.take() {
            self.tui.hide_overlay_by_id(id);
        }
        let editor: ComponentRef = self.editor.clone();
        self.tui.set_focus(Some(editor));
        self.tui.request_render(true, "queue-pane");
    }

    /// 원본 `#showQueuePane`: 세션 줄 항목만 보인다. 비어 있으면 알림만 낸다.
    fn show_queue_pane(&mut self, selected_index: usize) {
        let entries = self.session_queue_entries();
        if entries.is_empty() {
            self.status("No queued messages");
            return;
        }
        let events = self.queue_pane_events.clone();
        let (e_sel, e_del, e_move, e_close) = (events.clone(), events.clone(), events.clone(), events);
        let pane = queue_pane(
            entries,
            QueuedMessageSelectorOptions {
                selected_index,
                confirm_key: key("tui.select.confirm"),
                cancel_key: key("tui.select.cancel"),
                on_select: Box::new(move |e| e_sel.borrow_mut().push_back(SelectorEvent::Select(e.id.clone()))),
                on_delete: Box::new(move |e, index| e_del.borrow_mut().push_back(SelectorEvent::Preview(format!("{DELETE_TAG}:{index}:{}", e.id)))),
                on_move: Box::new(move |e, index, up| e_move.borrow_mut().push_back(SelectorEvent::Preview(format!("{MOVE_TAG}:{}:{index}:{}", if up { "up" } else { "down" }, e.id)))),
                on_cancel: Box::new(move || e_close.borrow_mut().push_back(SelectorEvent::Cancel)),
            },
        );
        let component: ComponentRef = component_ref(pane);
        let options = OverlayOptions { anchor: Some(OverlayAnchor::BottomCenter), width: Some(SizeValue::Percent(100.0)), max_height: Some(SizeValue::Percent(100.0)), margin: Some(OverlayMargin::all(0.0)), ..Default::default() };
        let id = self.tui.show_overlay(component.clone(), Some(options));
        self.queue_pane = Some(id);
        self.tui.set_focus(Some(component));
        self.tui.request_render(false, "queue-pane");
    }

    /// 창의 이벤트(선택·지움·옮김·닫기): 원본 `#showQueuePane`의 콜백들.
    pub(super) fn queue_pane_event(&mut self, event: SelectorEvent) {
        match event {
            SelectorEvent::Select(id) => {
                let restored = self.restore_queued_to_editor(&id);
                self.close_queue_pane();
                self.restore_status(restored);
            }
            SelectorEvent::Cancel => self.close_queue_pane(),
            SelectorEvent::Preview(tag) => {
                let mut parts = tag.splitn(2, ':');
                match (parts.next(), parts.next()) {
                    (Some(DELETE_TAG), Some(rest)) => {
                        let mut p = rest.splitn(2, ':');
                        let (Some(index), Some(id)) = (p.next().and_then(|s| s.parse::<usize>().ok()), p.next()) else { return };
                        let deleted = lock(&self.shared.queues).remove_by_id(id).is_some();
                        let remaining = self.session_queue_entries().len();
                        self.shared.update_pending();
                        let message = if deleted { "Deleted queued message" } else { "Queued message is no longer available" };
                        if remaining == 0 {
                            self.close_queue_pane();
                            self.status(message);
                            return;
                        }
                        self.status(message);
                        self.reopen_queue_pane(index.min(remaining - 1));
                    }
                    (Some(MOVE_TAG), Some(rest)) => {
                        let mut p = rest.splitn(3, ':');
                        let (Some(dir), Some(index), Some(id)) = (p.next(), p.next().and_then(|s| s.parse::<usize>().ok()), p.next()) else { return };
                        let up = dir == "up";
                        let moved = lock(&self.shared.queues).move_by_id(id, up);
                        self.shared.update_pending();
                        self.status(if moved { "Moved queued message" } else { "Queued message cannot move further" });
                        // 원본은 옮기기 전 항목 수(`entries.length`)로 위치를 가둔다.
                        let len = self.session_queue_entries().len();
                        let target = if up { index.saturating_sub(1) } else { index + 1 };
                        self.reopen_queue_pane(target.min(len.saturating_sub(1)));
                    }
                    _ => {}
                }
            }
        }
    }

    /// 원본 `refresh`: 창을 내리고 새 항목으로 다시 연다.
    fn reopen_queue_pane(&mut self, selected_index: usize) {
        if let Some(id) = self.queue_pane.take() {
            self.tui.hide_overlay_by_id(id);
        }
        self.show_queue_pane(selected_index);
    }

    /// 원본 `#showQueuedMessageSelector`.
    fn show_queue_selector(&mut self, entries: Vec<QueuedMessageEditEntry>, selected_index: usize) {
        let events = self.selector_events();
        let (e_sel, e_del, e_move, e_cancel) = (events.clone(), events.clone(), events.clone(), events);
        let selector = QueuedMessageSelector::new(
            entries,
            QueuedMessageSelectorOptions {
                selected_index,
                confirm_key: key("tui.select.confirm"),
                cancel_key: key("tui.select.cancel"),
                on_select: Box::new(move |e| e_sel.borrow_mut().push_back(SelectorEvent::Select(e.id.clone()))),
                on_delete: Box::new(move |e, index| e_del.borrow_mut().push_back(SelectorEvent::Preview(format!("{DELETE_TAG}:{index}:{}", e.id)))),
                on_move: Box::new(move |e, index, up| e_move.borrow_mut().push_back(SelectorEvent::Preview(format!("{MOVE_TAG}:{}:{index}:{}", if up { "up" } else { "down" }, e.id)))),
                on_cancel: Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
            },
        );
        let component: ComponentRef = component_ref(selector);
        self.open_selector(component.clone(), component, Box::new(queue_selector_event));
    }
}

/// 가장 나중에 선 항목의 위치(원본 `#newestQueuedMessageIndex`: id의 순번이 가장 큰 것, 같으면 앞의 것).
fn newest_index(entries: &[QueuedMessageEditEntry]) -> usize {
    let mut at = entries.len() - 1;
    let mut newest = f64::NEG_INFINITY;
    for (i, e) in entries.iter().enumerate() {
        let mut parts = e.id.split(':');
        let (Some(mode), Some(seq)) = (parts.next(), parts.next()) else { continue };
        if mode != "steer" && mode != "followUp" {
            continue;
        }
        if let Ok(n) = seq.parse::<u64>()
            && (n as f64) > newest
        {
            newest = n as f64;
            at = i;
        }
    }
    at
}

fn queue_selector_event(app: &mut App, event: SelectorEvent) {
    match event {
        SelectorEvent::Select(id) => {
            let restored = app.restore_queued_to_editor(&id);
            app.close_selector();
            app.restore_status(restored);
        }
        SelectorEvent::Cancel => app.close_selector(),
        SelectorEvent::Preview(tag) => {
            let mut parts = tag.splitn(2, ':');
            match (parts.next(), parts.next()) {
                (Some(DELETE_TAG), Some(rest)) => {
                    let mut p = rest.splitn(2, ':');
                    let (Some(index), Some(id)) = (p.next().and_then(|s| s.parse::<usize>().ok()), p.next()) else { return };
                    let deleted = app.delete_queued(id);
                    let next = app.editable_queued();
                    let message = if deleted { "Deleted queued message" } else { "Queued message is no longer available" };
                    if next.is_empty() {
                        app.close_selector();
                        app.status(message);
                        return;
                    }
                    app.status(message);
                    let at = index.min(next.len() - 1);
                    app.show_queue_selector(next, at);
                }
                (Some(MOVE_TAG), Some(rest)) => {
                    let mut p = rest.splitn(3, ':');
                    let (Some(dir), Some(index), Some(id)) = (p.next(), p.next().and_then(|s| s.parse::<usize>().ok()), p.next()) else { return };
                    let up = dir == "up";
                    let moved = app.move_queued_message(id, up);
                    let next = app.editable_queued();
                    if next.is_empty() {
                        app.close_selector();
                        app.status("Queued message is no longer available");
                        return;
                    }
                    let target = if up { index.saturating_sub(1) } else { index + 1 };
                    let at = if moved { target } else { index }.min(next.len() - 1);
                    app.status(if moved { "Moved queued message" } else { "Queued message cannot move further" });
                    app.show_queue_selector(next, at);
                }
                _ => {}
            }
        }
    }
}

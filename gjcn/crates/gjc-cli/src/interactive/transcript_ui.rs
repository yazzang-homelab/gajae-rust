//! `/transcript`: 대화 기록 살펴보기 오버레이(원본 `interactive-mode.ts`의 `showTranscriptViewer`·`#rebuildTranscriptRegistry`,
//! `selector-controller.ts`의 `showTranscriptViewer`, `transcript-viewer-overlay.ts`의 `transcriptViewerEntries`).
//!
//! 원본은 열려 있는 동안 에이전트 이벤트마다 세션 메시지로 항목을 다시 짓는다. 실행 중에는 실행기가 런타임을 쥐고 있으므로
//! 열 때 메시지를 떠 두고 `message_end`마다 덧붙여 같은 목록을 유지한다.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use gjc_core::event::AgentEvent;
use gjc_core::message::{AssistantContent, Message, UserContentBlock};
use gjc_tui::component::ComponentRef;
use gjc_tui::overlay::{OverlayAnchor, OverlayMargin, OverlayOptions, SizeValue};
use gjc_tui::tui::OverlayId;
use gjc_ui::components::transcript_viewer::{ToolDescriptor, TranscriptEntry, TranscriptViewerOptions, TranscriptViewerOverlay, compose_tool_text};
use serde_json::json;

use super::app::Shared;
use super::driver::App;
use crate::runtime::Runtime;

/// 오버레이가 낸 일(실행기 쪽 `pump`가 처리한다).
pub enum TranscriptEvent {
    Close,
    Copy(String),
}

/// 열려 있는 살펴보기 창.
pub struct Live {
    messages: Vec<Message>,
    viewer: Rc<RefCell<TranscriptViewerOverlay>>,
    overlay: OverlayId,
}

#[derive(Default)]
pub struct TranscriptState {
    pub live: RefCell<Option<Live>>,
    pub events: Rc<RefCell<VecDeque<TranscriptEvent>>>,
}

/// 원본 `#rebuildTranscriptRegistry` + `transcriptViewerEntries`: 사용자·개발자 글, 응답의 생각·글, 도구 호출(결과 짝지음).
/// custom 메시지(스킬 프롬프트·bash 실행 등)는 원본처럼 뺀다.
pub fn entries(messages: &[Message]) -> Vec<TranscriptEntry> {
    let mut results = HashMap::new();
    for m in messages {
        if let Message::ToolResult(r) = m {
            results.insert(r.tool_call_id.as_str(), r);
        }
    }
    let mut out = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let entry_id = index.to_string();
        let (role, content) = match message {
            Message::User(u) if u.custom.is_none() => ("user", &u.content),
            Message::Developer(d) => ("developer", &d.content),
            Message::Assistant(a) => {
                for (ci, content) in a.content.iter().enumerate() {
                    let item = |kind: &str, label: &str, text: &str| TranscriptEntry {
                        id: format!("entry:{entry_id}:content:{ci}"),
                        kind: kind.to_string(),
                        label: label.to_string(),
                        text: text.to_string(),
                        metadata: json!({"entryId": entry_id, "contentIndex": ci}),
                        copyable: true,
                        foldable: kind == "assistant-thinking",
                        raw_viewable: true,
                        tool: None,
                    };
                    match content {
                        AssistantContent::Thinking(t) if !t.thinking.trim().is_empty() => out.push(item("assistant-thinking", "Thinking", &t.thinking)),
                        AssistantContent::Text(t) if !t.text.trim().is_empty() => out.push(item("assistant-text", "Response", &t.text)),
                        AssistantContent::ToolCall(call) => {
                            let result = results.get(call.id.as_str());
                            let result_text = result
                                .map(|r| {
                                    r.content
                                        .iter()
                                        .filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None })
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                        .trim()
                                        .to_string()
                                })
                                .unwrap_or_default();
                            let is_error = result.is_some_and(|r| r.is_error);
                            let details = result.and_then(|r| r.details.as_ref());
                            let descriptor = ToolDescriptor::new(&call.name, &call.arguments, call.intent.as_deref(), &result_text, details, is_error, result.is_some());
                            // 복사 원문은 씻지 않은 원래 값으로 짓는다(원본 `composeToolText(payload)`).
                            let raw = ToolDescriptor {
                                name: call.name.clone(),
                                args: call.arguments.as_object().cloned().unwrap_or_default(),
                                intent: call.intent.clone(),
                                result_content: result_text.clone(),
                                ..descriptor.clone()
                            };
                            let mut metadata = json!({
                                "name": call.name,
                                "arguments": call.arguments,
                                "intent": call.intent,
                                "isError": is_error,
                                "resultText": result_text,
                                "hasResult": result.is_some(),
                                "detailsData": details,
                            });
                            // JSON.stringify는 undefined 칸을 뺀다.
                            if let Some(map) = metadata.as_object_mut() {
                                map.retain(|k, v| !(v.is_null() && (k == "intent" || k == "detailsData")));
                            }
                            out.push(TranscriptEntry {
                                id: format!("tool:{}", call.id),
                                kind: "tool".to_string(),
                                label: call.name.clone(),
                                text: compose_tool_text(&raw),
                                metadata,
                                copyable: true,
                                foldable: true,
                                raw_viewable: true,
                                tool: Some(descriptor),
                            });
                        }
                        _ => {}
                    }
                }
                continue;
            }
            _ => continue,
        };
        let text = content.joined_text();
        if !text.trim().is_empty() {
            out.push(TranscriptEntry {
                id: format!("entry:{entry_id}"),
                kind: "user".to_string(),
                label: "User".to_string(),
                text,
                metadata: json!({"role": role}),
                copyable: true,
                foldable: false,
                raw_viewable: true,
                tool: None,
            });
        }
    }
    out
}

/// 원본 `TranscriptItemRegistry.register`: 같은 id(도구 호출 id가 겹친 경우)를 두 번 올리면 예외로 멈춘다.
fn duplicate_id(entries: &[TranscriptEntry]) -> Option<&str> {
    let mut seen = std::collections::HashSet::new();
    entries.iter().map(|e| e.id.as_str()).find(|id| !seen.insert(*id))
}

/// 열려 있으면 끝난 메시지를 덧붙여 항목을 다시 짓는다(원본 이벤트마다의 `refreshTranscriptViewer`).
pub fn on_event(shared: &Shared, event: &AgentEvent) {
    let AgentEvent::MessageEnd { message } = event else { return };
    let mut live = shared.transcript.live.borrow_mut();
    let Some(live) = live.as_mut() else { return };
    live.messages.push(message.clone());
    let rebuilt = entries(&live.messages);
    if duplicate_id(&rebuilt).is_none() {
        live.viewer.borrow_mut().set_entries(rebuilt);
    }
    (shared.request)();
}

impl App {
    /// 원본 `showTranscriptViewer`: 이미 열려 있으면 아무것도 하지 않는다.
    pub(super) fn show_transcript_viewer(&mut self, rt: &Runtime) {
        if self.shared.transcript.live.borrow().is_some() {
            return;
        }
        let messages: Vec<Message> = rt.history().iter().filter(|m| !rt.is_injected_context(m)).cloned().collect();
        let initial = entries(&messages);
        if let Some(id) = duplicate_id(&initial) {
            self.shared.chat.borrow_mut().show_error(&format!("Transcript item already registered: {id}"));
            return;
        }
        let events = self.shared.transcript.events.clone();
        let (e_close, e_copy) = (events.clone(), events);
        let request = self.shared.request.clone();
        let term = self.term.clone();
        let viewer = TranscriptViewerOverlay::new(
            initial,
            TranscriptViewerOptions {
                on_close: Box::new(move || e_close.borrow_mut().push_back(TranscriptEvent::Close)),
                copy_to_clipboard: Box::new(move |text| e_copy.borrow_mut().push_back(TranscriptEvent::Copy(text))),
                request_render: Box::new(move || request()),
                terminal_rows: Box::new(move || gjc_tui::terminal::Terminal::rows(&term)),
            },
        );
        let viewer = Rc::new(RefCell::new(viewer));
        let component: ComponentRef = viewer.clone();
        let options = OverlayOptions { anchor: Some(OverlayAnchor::BottomCenter), width: Some(SizeValue::Percent(100.0)), max_height: Some(SizeValue::Percent(100.0)), margin: Some(OverlayMargin::all(0.0)), ..Default::default() };
        let overlay = self.tui.show_overlay(component.clone(), Some(options));
        *self.shared.transcript.live.borrow_mut() = Some(Live { messages, viewer, overlay });
        self.tui.set_focus(Some(component));
        self.tui.request_render(false, "transcript");
    }

    fn close_transcript_viewer(&mut self) {
        let Some(live) = self.shared.transcript.live.borrow_mut().take() else { return };
        self.tui.hide_overlay_by_id(live.overlay);
        let editor: ComponentRef = self.editor.clone();
        self.tui.set_focus(Some(editor));
        self.tui.request_render(true, "transcript");
    }

    /// 오버레이가 쌓은 일을 처리한다.
    pub(super) fn pump_transcript(&mut self) {
        loop {
            let Some(event) = self.shared.transcript.events.borrow_mut().pop_front() else { return };
            match event {
                TranscriptEvent::Close => self.close_transcript_viewer(),
                TranscriptEvent::Copy(text) => {
                    if super::cmd_session::copy_to_clipboard(self, &text).is_err() {
                        self.shared.chat.borrow_mut().show_error("Failed to copy transcript entry to clipboard.");
                    }
                }
            }
        }
    }
}

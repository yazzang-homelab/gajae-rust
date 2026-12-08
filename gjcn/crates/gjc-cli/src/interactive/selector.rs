//! 선택기 호스트(원본 `selector-controller.ts`의 `showSelector`): 선택기를 입력창 자리에 끼우고 키 입력을 그쪽으로 보내며, 닫을 때
//! 입력창과 포커스를 되돌린다.
//!
//! 원본은 선택기 컴포넌트가 `onSelect`·`onCancel` 콜백으로 컨트롤러를 부른다. 여기서는 콜백이 `SelectorEvent`를 큐에 싣고,
//! 화면 구동기(`pump`)가 큐를 비우며 선택기를 연 쪽이 준 처리기에 `&mut App`과 함께 넘긴다(콜백은 앱을 빌릴 수 없다).
//! 처리기가 `close_selector`를 부르는 것이 원본의 `done()`이다.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use gjc_tui::component::{ComponentRef, Container};
use gjc_tui::components::SelectItem;
use gjc_ui::components::chrome::{FramedSelectOptions, framed_select};

use super::driver::App;

/// 선택기가 앱에 알리는 일.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectorEvent {
    /// 항목을 골랐다(값).
    Select(String),
    /// 닫기 요청(Esc).
    Cancel,
    /// 목록의 선택 위치가 바뀌었다(테마 미리보기 등).
    Preview(String),
}

pub type SelectorEvents = Rc<RefCell<VecDeque<SelectorEvent>>>;
pub type SelectorHandler = Box<dyn FnMut(&mut App, SelectorEvent)>;

struct Active {
    id: u64,
    handler: Option<SelectorHandler>,
}

/// Background session-list load payload: rows + optional held-session probe map.
pub type SessionListPayload = (
    Vec<gjc_ui::components::session_selector::SessionRow>,
    Option<std::collections::HashMap<String, gjc_session::ownership::SessionHeldError>>,
);

/// 다른 스레드가 읽는 중인 세션 목록(원본 `showSessionSelector`의 `await listForResumePickerReadOnly()`): 다 읽으면 선택기를 연다.
pub struct PendingSessions {
    pub rx: std::sync::mpsc::Receiver<SessionListPayload>,
    /// 요청 시점의 열린 세션 파일(삭제·별 표시가 활성 세션을 가려내는 데 쓴다).
    pub current: Option<String>,
}

/// 세션 선택기 안에서 진행 중인 비동기 `Continue here` 인계(원본 `SessionSelectorComponent` `HandingOver`).
pub struct PendingHandover {
    pub selector: Rc<RefCell<gjc_ui::components::session_selector::SessionSelectorComponent>>,
    pub rx: std::sync::mpsc::Receiver<(
        gjc_ui::components::session_selector::HandoverOutcome,
        Option<gjc_session::ownership::SessionOwnerClaim>,
    )>,
    pub generation: u64,
}

pub struct SelectorState {
    /// 입력창이 들어 있는 컨테이너(원본 `editorContainer`). 선택기가 열리면 입력창을 떼고 선택기를 넣는다.
    pub editor_container: Rc<RefCell<Container>>,
    pub events: SelectorEvents,
    active: Option<Active>,
    next_id: u64,
    pub pending_sessions: Option<PendingSessions>,
    pub pending_handover: Option<PendingHandover>,
    /// `Continue here` 인계로 먼저 획득해 둔 입장 클레임(실제 `resume` 전환이 끝날 때까지 유지).
    pub handover_claim: Option<(String, gjc_session::ownership::SessionOwnerClaim)>,
}

impl SelectorState {
    pub fn new(editor_container: Rc<RefCell<Container>>) -> Self {
        Self {
            editor_container,
            events: Rc::new(RefCell::new(VecDeque::new())),
            active: None,
            next_id: 0,
            pending_sessions: None,
            pending_handover: None,
            handover_claim: None,
        }
    }
}

impl App {
    /// 원본 `showSelector`: `component`를 입력창 자리에 끼우고 `focus`에 키 입력을 준다.
    /// 열린 선택기의 세대 번호(`#selectorGeneration`)를 돌려준다.
    pub fn open_selector(&mut self, component: ComponentRef, focus: ComponentRef, handler: SelectorHandler) -> u64 {
        {
            let mut c = self.sel.editor_container.borrow_mut();
            c.detach_all();
            c.add_child(component);
        }
        self.sel.next_id = self.sel.next_id.saturating_add(1);
        let id = self.sel.next_id;
        self.sel.active = Some(Active { id, handler: Some(handler) });
        self.sel.events.borrow_mut().clear();
        self.tui.set_focus(Some(focus));
        self.dirty.set(true);
        id
    }

    /// 현재 열려 있는 선택기의 세대 번호(닫혀 있으면 `None`).
    pub fn active_selector_generation(&self) -> Option<u64> {
        self.sel.active.as_ref().map(|a| a.id)
    }

    /// `generation`이 현재 열려 있는 선택기와 일치할 때만 닫는다(원본 `#selectorGeneration` 가드).
    /// 이미 다른 선택기로 바뀐 뒤에 도착한 낡은 `done()` 호출은 무시한다.
    pub fn close_selector_if_generation(&mut self, generation: u64) {
        if self.sel.active.as_ref().is_some_and(|a| a.id == generation) {
            self.close_selector();
        }
    }

    /// 원본 `done()`(`restoreComposer`): 선택기를 걷어 내고 입력창과 포커스를 되돌린다.
    pub fn close_selector(&mut self) {
        if self.sel.active.take().is_none() {
            return;
        }
        self.sel.next_id = self.sel.next_id.saturating_add(1);
        self.sel.pending_handover = None;
        // 원본 `restoreComposer`: 펫이 켜져 있으면 프레임 에디터를, 아니면 컴포저를 되돌린다(포커스는 언제나 안쪽 편집기).
        let mounted: ComponentRef = self.pet.borrow().composer_component();
        {
            let mut c = self.sel.editor_container.borrow_mut();
            c.clear();
            c.add_child(mounted);
        }
        let editor: ComponentRef = self.editor.clone();
        self.tui.set_focus(Some(editor));
        self.dirty.set(true);
    }

    /// 선택기가 열려 있는가.
    pub fn selector_open(&self) -> bool {
        self.sel.active.is_some()
    }

    /// 선택기 콜백이 쓰는 큐 손잡이.
    pub fn selector_events(&self) -> SelectorEvents {
        self.sel.events.clone()
    }

    /// 쌓인 선택기 이벤트를 처리기에 넘긴다.
    pub(super) fn pump_selector(&mut self) {
        // 세션 목록 읽기가 끝났으면 선택기를 연다(읽는 동안 입력·렌더는 멈추지 않는다).
        if let Some(pending) = self.sel.pending_sessions.as_ref() {
            match pending.rx.try_recv() {
                Ok((rows, held)) => {
                    let current = self.sel.pending_sessions.take().and_then(|p| p.current);
                    self.open_session_selector(rows, current, held);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.sel.pending_sessions = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        // 진행 중인 `Continue here` 비동기 인계 결과를 선택기에 반영한다.
        if let Some(pending) = self.sel.pending_handover.as_ref() {
            match pending.rx.try_recv() {
                Ok((outcome, claim)) => {
                    let pending = self.sel.pending_handover.take();
                    if let Some(pending) = pending
                        && self.sel.active.as_ref().is_some_and(|a| a.id == pending.generation)
                    {
                        if let Some(claim) = claim {
                            let sid = claim.session_id().to_string();
                            self.sel.handover_claim = Some((sid, claim));
                        }
                        pending.selector.borrow_mut().finish_handover(outcome);
                        self.dirty.set(true);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let pending = self.sel.pending_handover.take();
                    if let Some(pending) = pending
                        && self.sel.active.as_ref().is_some_and(|a| a.id == pending.generation)
                    {
                        pending.selector.borrow_mut().finish_handover(
                            gjc_ui::components::session_selector::HandoverOutcome::Failed(
                                "The session handover task ended unexpectedly.".into(),
                            ),
                        );
                        self.dirty.set(true);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.pump_transcript();
        self.pump_sessions_dashboard();
        // 대기열 창(오버레이)의 이벤트: 선택기와 따로 쌓인다.
        loop {
            let Some(event) = self.queue_pane_events.borrow_mut().pop_front() else { break };
            if self.queue_pane.is_some() {
                self.queue_pane_event(event);
            }
        }
        loop {
            let Some(event) = self.sel.events.borrow_mut().pop_front() else { return };
            let Some(active) = self.sel.active.as_mut() else { continue };
            let id = active.id;
            let Some(mut handler) = active.handler.take() else { continue };
            handler(self, event);
            if let Some(active) = self.sel.active.as_mut()
                && active.id == id
            {
                active.handler = Some(handler);
            }
        }
    }

    /// 원본 `FramedSelect` 한 줄짜리 선택기(thinking 제외 대부분)를 열고 이벤트를 `handler`로 보낸다.
    pub fn open_framed_select(&mut self, title: Option<&str>, items: &[SelectItem], max_visible: usize, selected: Option<&str>, handler: SelectorHandler) {
        let events = self.selector_events();
        let (e1, e2, e3) = (events.clone(), events.clone(), events);
        let framed = framed_select(
            title,
            items,
            FramedSelectOptions {
                max_visible: Some(max_visible),
                selected_value: selected.map(str::to_string),
                on_select: Some(Box::new(move |item| e1.borrow_mut().push_back(SelectorEvent::Select(item.value.clone())))),
                on_cancel: Some(Box::new(move || e2.borrow_mut().push_back(SelectorEvent::Cancel))),
                on_selection_change: Some(Box::new(move |item| e3.borrow_mut().push_back(SelectorEvent::Preview(item.value.clone())))),
            },
        );
        let focus: ComponentRef = framed.select_list.clone();
        let component: ComponentRef = Rc::new(RefCell::new(framed.container));
        self.open_selector(component, focus, handler);
    }
}

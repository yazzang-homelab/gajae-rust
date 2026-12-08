//! 대화 화면과 이벤트 반영(원본 `controllers/event-controller.ts`와 `utils/ui-helpers.ts`의 `addMessageToChat`·`showStatus`·`showError`·
//! `showWarning`). 에이전트 이벤트를 받아 채팅 컨테이너의 컴포넌트(사용자 메시지·어시스턴트 스트리밍·도구 실행 상자·압축 요약)를 만들고 고친다.
//!
//! 이식하지 않은 것(이유): IRC 관찰·`custom` 메시지의 확장 렌더러·
//! 재시도 카운트다운 로더(자동 재시도 상태기계가 이 실행기에 없다)·TTSR 침묵·완료 알림·프롬프트 제안·TODO 패널은 낸 적이 없다.
//! 압축이 끝났을 때 원본은 세션 메시지로 대화를 통째로 다시 지으나(`rebuildChatFromMessages`), 여기서는 요약 상자를 뒤에 붙인다.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gjc_core::message::{AssistantContent, AssistantMessage, Message, StopReason, UserContent};
use gjc_core::AgentEvent;
use gjc_tui::animation_scheduler::AnimationScheduler;
use gjc_tui::component::{Component, ComponentRef, Container};
use gjc_tui::components::{Spacer, Text};
use gjc_ui::components::assistant_message::{AssistantMessageComponent, AssistantMessageOptions, SILENT_ABORT_MARKER, is_silent_abort};
use gjc_session::DisplayItem;
use gjc_ui::components::bash_execution::BashExecutionComponent;
use gjc_ui::components::custom_message::CustomMessageComponent;
use gjc_ui::components::skill_message::{SkillMessageComponent, SkillPromptView};
use gjc_ui::components::message_frame::{FramedContent, FramedMessage};
use gjc_ui::components::summary_message::{BranchSummaryMessage, BranchSummaryMessageComponent, CompactionSummaryMessage, CompactionSummaryMessageComponent};
use gjc_ui::components::read_tool_group::{ReadToolGroupComponent, read_args_have_target, read_args_target_internal_url};
use gjc_ui::components::tool_execution::{ToolExecutionComponent, ToolExecutionOptions};
use gjc_ui::components::user_message::UserMessageComponent;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::tool_render::ToolResultView;
use serde_json::Value;

use crate::print::TOOL_LABELS;

/// 대화 컨테이너의 직계 자식 상한과, 상한을 넘으면 한 번에 접는 묶음 크기(원본 `ui-helpers.ts`의 `CHAT_CHILD_CAP`·`CHAT_COLLAPSE_BATCH_SIZE`).
const CHAT_CHILD_CAP: usize = 400;
const CHAT_COLLAPSE_BATCH_SIZE: usize = 300;

/// 접힌 오래된 대화 자리표시(원본 `CollapsedChatHistoryComponent`): `[N earlier messages collapsed — HH:MM to HH:MM]`.
struct CollapsedChatHistory {
    count: usize,
    start_ms: u64,
    end_ms: u64,
}

/// 원본 `formatChatCollapseTime`: 로컬 시각 `HH:MM`(24시간제).
fn collapse_time(epoch_ms: u64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(epoch_ms as i64).single().map_or_else(String::new, |t| t.format("%H:%M").to_string())
}

impl Component for CollapsedChatHistory {
    fn render(&mut self, _width: usize) -> Vec<String> {
        let label = format!("[{} earlier messages collapsed — {} to {}]", self.count, collapse_time(self.start_ms), collapse_time(self.end_ms));
        vec![theme().fg(ThemeColor::Dim, &label)]
    }
    fn name(&self) -> &'static str {
        "CollapsedChatHistory"
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn addr(c: &ComponentRef) -> usize {
    Rc::as_ptr(c) as *const () as usize
}

/// 대기 중인 도구 한 칸의 핸들(원본 `ToolExecutionHandle`): 도구 상자이거나 연속 `read`를 묶는 `ReadToolGroupComponent`.
#[derive(Clone)]
enum ToolHandle {
    Exec(Rc<RefCell<ToolExecutionComponent>>),
    Group(Rc<RefCell<ReadToolGroupComponent>>),
}

impl ToolHandle {
    fn addr(&self) -> usize {
        match self {
            ToolHandle::Exec(c) => Rc::as_ptr(c) as *const () as usize,
            ToolHandle::Group(c) => Rc::as_ptr(c) as *const () as usize,
        }
    }
    fn update_args(&self, args: &Value, id: &str, now_ms: u64) {
        match self {
            ToolHandle::Exec(c) => c.borrow_mut().update_args(args.clone(), now_ms),
            ToolHandle::Group(c) => c.borrow_mut().update_args(args, id),
        }
    }
    fn update_result(&self, view: ToolResultView, is_partial: bool, id: &str, now_ms: u64) {
        match self {
            ToolHandle::Exec(c) => c.borrow_mut().update_result(view, is_partial, now_ms),
            ToolHandle::Group(c) => c.borrow_mut().update_result(&view, is_partial, id),
        }
    }
    fn set_args_complete(&self, now_ms: u64) {
        match self {
            ToolHandle::Exec(c) => c.borrow_mut().set_args_complete(now_ms),
            ToolHandle::Group(c) => c.borrow_mut().set_args_complete(),
        }
    }
    fn set_expanded(&self, expanded: bool) {
        match self {
            ToolHandle::Exec(c) => c.borrow_mut().set_expanded(expanded),
            ToolHandle::Group(c) => c.borrow_mut().set_expanded(expanded),
        }
    }
}

pub struct Chat {
    pub container: Rc<RefCell<Container>>,
    /// 확장 도구의 (이름, `label`)(원본 `tool?.label ?? toolName`). 내장 도구는 `TOOL_LABELS`가 정한다.
    pub ext_labels: Vec<(String, String)>,
    /// 자식을 붙인 시각(원본 `chatChildAddedAt`)과 지금 있는 접힘 자리표시. 주소로 찾는다.
    added_at: HashMap<usize, u64>,
    placeholders: HashMap<usize, Rc<RefCell<CollapsedChatHistory>>>,
    /// 지금 도는 `!` 명령 블록(원본 `ctx.bashComponent`): 접지 않는다.
    pub active_bash: Option<ComponentRef>,
    scheduler: Rc<RefCell<AnimationScheduler>>,
    request: Rc<dyn Fn()>,
    clock: Rc<dyn Fn() -> u64>,
    cwd: String,
    home: String,
    streaming: Option<Rc<RefCell<AssistantMessageComponent>>>,
    streaming_message: Option<AssistantMessage>,
    /// 마지막으로 끝난 어시스턴트 메시지의 출력 속도 입력(원본 상태줄이 `session.state.messages`에서 찾는 마지막 어시스턴트).
    last_rate_input: Option<gjc_ui::status_line::token_rate::RateMessage>,
    /// 원본 `#lastTokensPerSecond`·`#lastTokensPerSecondTimestamp`: 속도를 잴 수 없게 되어도 같은 메시지면 마지막 값을 보여 준다.
    last_tokens_per_second: Option<(f64, Option<f64>)>,
    /// 델타마다 마크다운을 다시 짜지 않도록 가장 최근 메시지만 쥐고 렌더 직전에 한 번 반영한다(원본 `#queueAssistantText`).
    presentation: Option<Arc<AssistantMessage>>,
    pending_tools: HashMap<String, ToolHandle>,
    /// 뒤로 넘긴 도구 호출(원본 `#backgroundToolCallIds`): `async.state === "running"`으로 끝난 호출은 `agent_end`가 지나도 대기 목록에 남는다.
    background_tool_ids: std::collections::HashSet<String>,
    all_tools: Vec<ToolHandle>,
    /// Ctrl+O로 함께 펴고 접는 스킬 메시지(원본은 대화창 자식 중 `setExpanded`가 있는 것 전부).
    skill_messages: Vec<Rc<RefCell<SkillMessageComponent>>>,
    /// 지금 이어 묶고 있는 `read` 묶음(원본 `#lastReadGroup`)과 호출 인자·호출을 낸 어시스턴트 컴포넌트(원본 `#readToolCallArgs`·`#readToolCallAssistantComponents`).
    last_read_group: Option<Rc<RefCell<ReadToolGroupComponent>>>,
    read_call_args: HashMap<String, Value>,
    read_call_assistants: HashMap<String, Rc<RefCell<AssistantMessageComponent>>>,
    last_assistant: Option<Rc<RefCell<AssistantMessageComponent>>>,
    last_thinking_count: usize,
    /// 설정 `read.toolResultPreview`(기본 꺼짐).
    pub read_result_preview: bool,
    pub tool_output_expanded: bool,
    last_status: Option<(ComponentRef, Rc<RefCell<Text>>)>,
    last_intent: Option<String>,
    /// 방금 화면에 먼저 올린 내 입력의 글(원본 `optimisticUserMessageSignature`).
    pub optimistic: Option<String>,
    /// 조용한 중단(대기 중 steer를 이어받으려는 Esc)이면 "Operation aborted"를 내지 않는다.
    pub silent_abort: Rc<Cell<bool>>,
    /// 새 작업 메시지(`Working…`)로 바꿀 문구. 앱이 활동 표시줄에 반영한다.
    pub working_message: Option<String>,
    pub hide_thinking: bool,
    /// 사용량 집계: 완성된 어시스턴트 메시지마다 더한다.
    pub usage: gjc_ui::status_line::types::UsageStats,
    /// 수동 뷰포트의 "새 출력" 판(원본 `#viewportOutputRevision`): 대화 내용이 눈에 보이게 바뀔 때마다 올린다.
    pub output_revision: u64,
    /// 대화 정체(원본 `#viewportOutputIdentity`): `reset`으로 새 대화가 시작되면 올린다.
    pub output_generation: u64,
    /// 화면에 덧붙인 비합성 사용자 메시지의 뷰포트 앵커 id(덧붙인 순서). 턴 이동(`transcript_turns.rs`)의 동기화 입력이다.
    /// 합성(`replay`) 메시지는 원본처럼 앵커를 갖지 않는다.
    pub turn_anchor_ids: Vec<String>,
    /// 세션 엔트리 id가 없는 사용자 메시지의 차례 id(원본 `occurrence` 갈래).
    next_turn_occurrence: usize,
}

pub fn user_text(content: &UserContent) -> String {
    match content {
        UserContent::Text(t) => t.clone(),
        UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
                gjc_core::message::UserContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// 원본 `imageReferenceNumbers`: 편집기가 붙인 이미지에 쓰는 `[image N]`(N은 1 이상) 번호를 글 차례대로(반복 포함).
/// `source="..."` 속성 안의 `[image N]`은 건너뛴다(`1b19bd0d7d`).
pub fn image_reference_numbers(text: &str) -> Vec<usize> {
    crate::clipboard::image_reference_numbers(text)
}

/// 원본 `withUnreferencedImageMarkers`: 사용자 메시지 글 뒤에, 글이 `[image N]`으로 가리키지 않은 이미지마다 `[image: <mime>]` 표지를 단다.
/// 번호가 모두 붙은 이미지 안이면 번호로 가리키고, 아니면 앞에서부터 가리킨 수만큼을 뺀다(편집기는 자리표시 차례대로 이미지를 보낸다).
pub fn with_image_markers(text: &str, mime_types: &[&str]) -> String {
    if mime_types.is_empty() {
        return text.to_string();
    }
    let mut references: Vec<usize> = Vec::new();
    for n in image_reference_numbers(text) {
        if !references.contains(&n) {
            references.push(n);
        }
    }
    let by_number = references.iter().all(|n| *n <= mime_types.len());
    let markers: Vec<String> = mime_types
        .iter()
        .enumerate()
        .filter(|(i, _)| if by_number { !references.contains(&(i + 1)) } else { *i >= references.len() })
        .map(|(_, mime)| format!("[image: {mime}]"))
        .collect();
    if markers.is_empty() {
        text.to_string()
    } else if text.is_empty() {
        markers.join(" ")
    } else {
        format!("{text}\n\n{}", markers.join(" "))
    }
}

/// 대화에 그리는 사용자 메시지 글: 글 블록과 가리키지 않은 이미지 표지.
pub fn user_display_text(content: &UserContent) -> String {
    let text = user_text(content);
    let UserContent::Blocks(blocks) = content else { return text };
    let mimes: Vec<&str> = blocks.iter().filter_map(|b| if let gjc_core::message::UserContentBlock::Image(i) = b { Some(i.mime_type.as_str()) } else { None }).collect();
    with_image_markers(&text, &mimes)
}

impl Chat {
    pub fn new(
        container: Rc<RefCell<Container>>,
        scheduler: Rc<RefCell<AnimationScheduler>>,
        request: Rc<dyn Fn()>,
        clock: Rc<dyn Fn() -> u64>,
        cwd: &str,
        home: &str,
        hide_thinking: bool,
    ) -> Self {
        Self {
            ext_labels: Vec::new(),
            container,
            added_at: HashMap::new(),
            placeholders: HashMap::new(),
            active_bash: None,
            scheduler,
            request,
            clock,
            cwd: cwd.to_string(),
            home: home.to_string(),
            streaming: None,
            streaming_message: None,
            last_rate_input: None,
            last_tokens_per_second: None,
            presentation: None,
            pending_tools: HashMap::new(),
            background_tool_ids: std::collections::HashSet::new(),
            all_tools: Vec::new(),
            skill_messages: Vec::new(),
            last_read_group: None,
            read_call_args: HashMap::new(),
            read_call_assistants: HashMap::new(),
            last_assistant: None,
            last_thinking_count: 0,
            read_result_preview: false,
            tool_output_expanded: false,
            last_status: None,
            last_intent: None,
            optimistic: None,
            silent_abort: Rc::new(Cell::new(false)),
            working_message: None,
            hide_thinking,
            usage: Default::default(),
            output_revision: 0,
            output_generation: 0,
            turn_anchor_ids: Vec::new(),
            next_turn_occurrence: 0,
        }
    }

    /// 원본 `#runNewSessionFlow`·`handleContextClearCommand`의 화면 비우기: 대화를 지우고 스트리밍·도구·사용량 상태를 처음으로 되돌린다.
    pub fn reset(&mut self) {
        self.container.borrow_mut().clear();
        self.added_at.clear();
        self.placeholders.clear();
        self.streaming = None;
        self.streaming_message = None;
        self.presentation = None;
        self.pending_tools.clear();
        self.background_tool_ids.clear();
        self.all_tools.clear();
        self.skill_messages.clear();
        self.last_read_group = None;
        self.read_call_args.clear();
        self.read_call_assistants.clear();
        self.last_assistant = None;
        self.last_status = None;
        self.last_intent = None;
        self.optimistic = None;
        self.turn_anchor_ids.clear();
        self.usage = Default::default();
        self.last_rate_input = None;
        self.output_generation += 1;
        self.output_revision = 0;
        (self.request)();
    }

    /// 원본 `recordVisibleTranscriptMutation`: 보이는 대화가 바뀐 판을 올린다(수동 뷰포트의 "새 출력" 알림이 본다).
    fn record_visible_transcript_mutation(&mut self) {
        self.output_revision += 1;
    }

    pub fn add(&mut self, c: ComponentRef) {
        self.added_at.insert(addr(&c), epoch_ms());
        self.container.borrow_mut().add_child(c);
        self.trim_children();
        self.last_status = None;
        (self.request)();
    }

    /// 원본 `trimChatChildren`: 직계 자식이 상한(400)을 넘으면 가장 오래된 끝난 자식들을 묶음(300)마다 접힘 자리표시 하나로 바꾼다.
    /// 돌고 있는 자식(대기 도구·`!` 블록·스트리밍 중 메시지)과 이미 있는 자리표시는 접지 않는다.
    fn trim_children(&mut self) {
        if self.container.borrow().children.len() <= CHAT_CHILD_CAP {
            return;
        }
        let mut active: std::collections::HashSet<usize> = self.pending_tools.values().map(ToolHandle::addr).collect();
        active.extend(self.last_read_group.iter().map(|g| Rc::as_ptr(g) as *const () as usize));
        active.extend(self.streaming.iter().map(|s| Rc::as_ptr(s) as *const () as usize));
        active.extend(self.active_bash.iter().map(addr));
        let mut container = self.container.borrow_mut();
        let mut children = std::mem::take(&mut container.children);
        let mut scan_from = 0;
        let mut dropped: Vec<ComponentRef> = Vec::new();
        while children.len() > CHAT_CHILD_CAP {
            let skip = |c: &ComponentRef| active.contains(&addr(c)) || self.placeholders.contains_key(&addr(c));
            while scan_from < children.len() && skip(&children[scan_from]) {
                scan_from += 1;
            }
            if scan_from >= children.len() {
                break;
            }
            let max_end = children.len().min(scan_from + CHAT_COLLAPSE_BATCH_SIZE);
            let mut end = scan_from;
            while end < max_end && !skip(&children[end]) {
                end += 1;
            }
            let count = end - scan_from;
            let merge_target = (scan_from > 0).then(|| self.placeholders.get(&addr(&children[scan_from - 1])).cloned()).flatten();
            if merge_target.is_none() && count <= 1 {
                scan_from += count.max(1);
                continue;
            }
            let start_ms = self.added_at.get(&addr(&children[scan_from])).copied().unwrap_or_else(epoch_ms);
            let end_ms = self.added_at.get(&addr(&children[end - 1])).copied().unwrap_or_else(epoch_ms);
            let removed: Vec<ComponentRef> = children.drain(scan_from..end).collect();
            for c in &removed {
                self.added_at.remove(&addr(c));
            }
            match merge_target {
                Some(target) => {
                    let mut t = target.borrow_mut();
                    t.count += count;
                    t.start_ms = t.start_ms.min(start_ms);
                    t.end_ms = t.end_ms.max(end_ms);
                }
                None => {
                    let ph = Rc::new(RefCell::new(CollapsedChatHistory { count, start_ms, end_ms }));
                    let r: ComponentRef = ph.clone();
                    self.added_at.insert(addr(&r), start_ms);
                    self.placeholders.insert(addr(&r), ph);
                    children.insert(scan_from, r);
                    scan_from += 1;
                }
            }
            dropped.extend(removed);
        }
        container.replace_children(children);
        drop(container);
        for c in &dropped {
            c.borrow_mut().dispose();
        }
        if !dropped.is_empty() {
            let gone: std::collections::HashSet<usize> = dropped.iter().map(addr).collect();
            self.all_tools.retain(|t| !gone.contains(&t.addr()));
            self.skill_messages.retain(|c| !gone.contains(&(Rc::as_ptr(c) as *const () as usize)));
        }
    }

    /// 원본 `showStatus`: 연달아 낸 상태 줄은 앞의 것을 덮어쓴다.
    pub fn show_status(&mut self, message: &str) {
        self.show_status_styled(&theme().fg(ThemeColor::Dim, message));
    }

    /// 원본 `showStatus(message, { dim: false })`: 이미 색을 입힌 글을 그대로 상태 줄로 낸다.
    pub fn show_status_styled(&mut self, rendered: &str) {
        let rendered = rendered.to_string();
        if let Some((_, text)) = &self.last_status {
            let last_is_status = self.container.borrow().children.last().is_some_and(|c| Rc::ptr_eq(c, &(text.clone() as ComponentRef)));
            if last_is_status {
                text.borrow_mut().set_text(rendered);
                (self.request)();
                return;
            }
        }
        let spacer: ComponentRef = Rc::new(RefCell::new(Spacer::new(1)));
        let text = Rc::new(RefCell::new(Text::new(rendered, 1, 0, None)));
        self.add(spacer.clone());
        self.add(text.clone());
        self.last_status = Some((spacer, text));
    }

    pub fn show_error(&mut self, message: &str) {
        self.add(Rc::new(RefCell::new(Spacer::new(1))));
        self.add(Rc::new(RefCell::new(Text::new(theme().fg(ThemeColor::Error, &format!("Error: {message}")), 1, 0, None))));
    }

    pub fn show_warning(&mut self, message: &str) {
        self.add(Rc::new(RefCell::new(Spacer::new(1))));
        self.add(Rc::new(RefCell::new(Text::new(theme().fg(ThemeColor::Warning, &format!("Warning: {message}")), 1, 0, None))));
    }

    /// 사용자 메시지 하나를 대화에 붙인다. 비합성이면 뷰포트 앵커를 단다(원본 `#userViewportAnchorId`):
    /// 세션 엔트리 id가 있으면 `user:entry:<id>`, 없으면 차례 갈래(`user:local:occurrence:<n>`).
    pub fn add_user_message(&mut self, text: &str, synthetic: bool) {
        self.add_user_message_anchored(text, synthetic, None);
    }

    pub fn add_user_message_anchored(&mut self, text: &str, synthetic: bool, entry_id: Option<&str>) {
        let anchor = if synthetic {
            None
        } else {
            let id = match entry_id {
                Some(entry) => format!("user:entry:{entry}"),
                None => {
                    let n = self.next_turn_occurrence;
                    self.next_turn_occurrence += 1;
                    format!("user:local:occurrence:{n}")
                }
            };
            self.turn_anchor_ids.push(id.clone());
            Some(id)
        };
        self.add(Rc::new(RefCell::new(UserMessageComponent::new(text, synthetic, anchor))));
    }

    /// 화면에 보이는 사용자 턴의 앵커 id 목록(원본 `getUserMessageViewportAnchorIds`의 이 실행기 몫: 덧붙인 순서).
    pub fn user_turn_anchor_ids(&self) -> &[String] {
        &self.turn_anchor_ids
    }

    /// 렌더 직전에 불린다: 쥐고 있던 최신 스트리밍 메시지를 컴포넌트에 반영한다.
    pub fn flush_presentation(&mut self) {
        if let (Some(msg), Some(c)) = (self.presentation.take(), &self.streaming) {
            c.borrow_mut().update_content(&msg, true);
            (self.request)();
        }
    }

    fn tool_options(&self) -> ToolExecutionOptions {
        // 원본 `resolveBashExpandKeyLabel`: `app.tools.expand`의 첫 키.
        let expand_key = gjc_tui::keybindings::with_keybindings(|kb| kb.get_keys("app.tools.expand").first().cloned());
        ToolExecutionOptions { home: Some(self.home.clone()), expand_key, ..Default::default() }
    }

    fn make_tool(&mut self, id: &str, name: &str, args: Value) -> Rc<RefCell<ToolExecutionComponent>> {
        self.last_read_group = None;
        let label = TOOL_LABELS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l).or_else(|| self.ext_labels.iter().find(|(n, l)| n == name && !l.is_empty()).map(|(_, l)| l.as_str()));
        let mut c = ToolExecutionComponent::new(name, args, self.tool_options(), label, None, self.scheduler.clone(), self.request.clone(), &self.cwd);
        c.set_expanded(self.tool_output_expanded);
        let c = Rc::new(RefCell::new(c));
        self.pending_tools.insert(id.to_string(), ToolHandle::Exec(c.clone()));
        self.all_tools.push(ToolHandle::Exec(c.clone()));
        self.add(Rc::new(RefCell::new(Text::new("", 0, 0, None))));
        self.add(c.clone());
        c
    }

    /// 원본 `#getReadGroup`: 이어 묶는 묶음이 없으면 빈 줄과 새 묶음을 대화에 붙인다.
    fn get_read_group(&mut self) -> Rc<RefCell<ReadToolGroupComponent>> {
        if let Some(g) = &self.last_read_group {
            return g.clone();
        }
        self.add(Rc::new(RefCell::new(Text::new("", 0, 0, None))));
        let mut group = ReadToolGroupComponent::new(self.read_result_preview, Some(self.home.clone()));
        group.set_expanded(self.tool_output_expanded);
        let group = Rc::new(RefCell::new(group));
        self.all_tools.push(ToolHandle::Group(group.clone()));
        self.add(group.clone());
        self.last_read_group = Some(group.clone());
        group
    }

    /// `read` 호출 하나를 묶음에 넣을 대상이면 참(원본: 대상이 있고 내부 URL이 아님).
    fn is_grouped_read(name: &str, args: &Value) -> bool {
        name == "read" && read_args_have_target(args) && !read_args_target_internal_url(args)
    }

    /// 원본 `#trackReadToolCall`.
    fn track_read_call(&mut self, id: &str, args: &Value) {
        if id.is_empty() {
            return;
        }
        let normalized = if args.is_object() { args.clone() } else { Value::Object(Default::default()) };
        self.read_call_args.insert(id.to_string(), normalized);
        if let Some(a) = self.streaming.clone().or_else(|| self.last_assistant.clone()) {
            self.read_call_assistants.insert(id.to_string(), a);
        }
    }

    /// `read` 호출을 묶음에 붙이고 대기 목록에 올린다. 이미 대기 중이면 인자만 고친다.
    fn attach_read_call(&mut self, id: &str, args: &Value) {
        self.track_read_call(id, args);
        if let Some(h) = self.pending_tools.get(id) {
            h.update_args(args, id, (self.clock)());
        } else {
            let group = self.get_read_group();
            group.borrow_mut().update_args(args, id);
            self.pending_tools.insert(id.to_string(), ToolHandle::Group(group));
        }
    }

    pub fn set_tools_expanded(&mut self, expanded: bool) {
        self.tool_output_expanded = expanded;
        for t in &self.all_tools {
            t.set_expanded(expanded);
        }
        for c in &self.skill_messages {
            c.borrow_mut().set_expanded(expanded);
        }
        // 도구 상자를 펴거나 접는 것도 보이는 대화 변화다(원본은 컴포넌트의 `onVisibleTranscriptMutation`이 올린다).
        self.record_visible_transcript_mutation();
        (self.request)();
    }

    fn update_working_message_from_intent(&mut self, intent: Option<&str>, hint: &str) {
        let Some(intent) = intent.map(str::trim).filter(|i| !i.is_empty()) else { return };
        if self.last_intent.as_deref() == Some(intent) {
            return;
        }
        self.last_intent = Some(intent.to_string());
        self.working_message = Some(format!("{intent}{hint}"));
    }

    /// 에이전트 이벤트 하나를 반영한다. 반환값은 사용자 메시지가 시작됐을 때 그 글(앱이 대기열 표시를 지우는 데 쓴다).
    pub fn on_event(&mut self, event: &AgentEvent, hint: &str) -> Option<String> {
        match event {
            AgentEvent::AgentStart => {
                self.last_intent = None;
                self.streaming = None;
                self.working_message = None;
            }
            AgentEvent::MessageStart { message } => return self.on_message_start(message),
            AgentEvent::MessageUpdate { message, assistant_message_event } => self.on_message_update(message, assistant_message_event, hint),
            AgentEvent::MessageEnd { message } => self.on_message_end(message),
            AgentEvent::ToolExecutionStart { tool_call_id, tool_name, args, intent, .. } => {
                self.update_working_message_from_intent(intent.as_deref(), hint);
                if !self.pending_tools.contains_key(tool_call_id) {
                    // 새 도구 상자·읽기 묶음이 대화에 붙는다(원본 `message_update`·`tool_execution_start`의 `recordVisibleTranscriptMutation`).
                    self.record_visible_transcript_mutation();
                    if Self::is_grouped_read(tool_name, args) {
                        self.attach_read_call(tool_call_id, args);
                    } else {
                        self.make_tool(tool_call_id, tool_name, args.clone());
                    }
                }
            }
            AgentEvent::ToolExecutionUpdate { tool_call_id, partial_result, .. } => {
                if let Some(c) = self.pending_tools.get(tool_call_id) {
                    // 원본 `#handleToolExecutionUpdate`: `async.state`가 completed/failed이면 부분 표시를 거두고 대기 목록에서 뺀다.
                    let async_state = partial_result.get("details").and_then(|d| d.get("async")).and_then(|a| a.get("state")).and_then(Value::as_str);
                    let final_async = matches!(async_state, Some("completed" | "failed"));
                    c.update_result(result_view(partial_result, async_state == Some("failed")), !final_async, tool_call_id, (self.clock)());
                    if final_async {
                        self.pending_tools.remove(tool_call_id);
                        self.background_tool_ids.remove(tool_call_id);
                    }
                    // 도구 진행 상자가 고치는 자리도 보이는 대화다.
                    self.record_visible_transcript_mutation();
                    (self.request)();
                }
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, tool_name, result, is_error } => self.on_tool_end(tool_call_id, tool_name, result, *is_error),
            AgentEvent::AgentEnd { .. } => {
                self.flush_presentation();
                self.working_message = None;
                if let Some(c) = self.streaming.take() {
                    self.container.borrow_mut().remove_child(&(c as ComponentRef));
                }
                self.streaming_message = None;
                // 원본 `#handleAgentEnd`: 뒤로 넘긴 호출(`#backgroundToolCallIds`)만 대기 목록에 남긴다.
                self.pending_tools.retain(|id, _| self.background_tool_ids.contains(id));
                self.background_tool_ids.retain(|id| self.pending_tools.contains_key(id));
                self.record_visible_transcript_mutation();
                (self.request)();
            }
            AgentEvent::Notice { level, message, .. } => match level.as_str() {
                "error" => self.show_error(message),
                "warning" => self.show_warning(message),
                _ => self.show_status(message),
            },
            // 원본 `#handleTodoReminder`: 끝나지 않은 할 일 알림 상자를 대화에 붙인다.
            AgentEvent::TodoReminder { todos, attempt, max_attempts } => {
                let contents: Vec<String> = todos.iter().map(|t| t.get("content").and_then(Value::as_str).unwrap_or_default().to_string()).collect();
                self.add(Rc::new(RefCell::new(gjc_ui::components::todo_reminder::TodoReminderComponent::new(&contents, *attempt as usize, *max_attempts as usize))));
                self.record_visible_transcript_mutation();
                (self.request)();
            }
            _ => {}
        }
        None
    }

    /// 원본 `#handleToolExecutionEnd`: `read`는 결과에 이미지가 있고 호출한 어시스턴트가 있으면 이미지를 그 메시지에 붙이고,
    /// 아니면 묶음에 결과를 반영한다.
    fn on_tool_end(&mut self, id: &str, name: &str, result: &Value, is_error: bool) {
        let view = result_view(result, is_error);
        if name == "read" {
            let images: Vec<gjc_core::message::ImageContent> = view
                .content
                .iter()
                .filter_map(|b| match b {
                    gjc_core::message::UserContentBlock::Image(i) if !i.data.is_empty() && !i.mime_type.is_empty() => Some(i.clone()),
                    _ => None,
                })
                .collect();
            let assistant = self.read_call_assistants.get(id).cloned();
            let running = result.get("details").and_then(|d| d.get("async")).and_then(|a| a.get("state")).and_then(Value::as_str) == Some("running");
            if let (false, Some(a)) = (images.is_empty(), &assistant) {
                a.borrow_mut().set_tool_result_images(id, &images);
                if let Some(c) = self.pending_tools.remove(id) {
                    c.update_result(view, false, id, (self.clock)());
                }
                if running {
                    self.background_tool_ids.insert(id.to_string());
                } else {
                    self.background_tool_ids.remove(id);
                    self.read_call_args.remove(id);
                    self.read_call_assistants.remove(id);
                }
            } else {
                let handle = match self.pending_tools.get(id) {
                    Some(h) => h.clone(),
                    None => {
                        let group = self.get_read_group();
                        if let Some(args) = self.read_call_args.get(id) {
                            group.borrow_mut().update_args(args, id);
                        }
                        let h = ToolHandle::Group(group);
                        self.pending_tools.insert(id.to_string(), h.clone());
                        h
                    }
                };
                handle.update_result(view, running, id, (self.clock)());
                if running {
                    self.background_tool_ids.insert(id.to_string());
                } else {
                    self.pending_tools.remove(id);
                    self.background_tool_ids.remove(id);
                    self.read_call_args.remove(id);
                    self.read_call_assistants.remove(id);
                }
            }
            self.record_visible_transcript_mutation();
            (self.request)();
        } else {
            // 원본 `#handleToolExecutionEnd`의 비-read 갈래: `async.state === "running"`이면 결과는 내되 ⏳ 상자·대기 목록에 남긴다.
            let running = result.get("details").and_then(|d| d.get("async")).and_then(|a| a.get("state")).and_then(Value::as_str) == Some("running");
            if let Some(c) = self.pending_tools.get(id).cloned() {
                c.update_result(view, running, id, (self.clock)());
                if running {
                    self.background_tool_ids.insert(id.to_string());
                } else {
                    self.pending_tools.remove(id);
                    self.background_tool_ids.remove(id);
                }
                self.record_visible_transcript_mutation();
                (self.request)();
            }
        }
    }

    fn on_message_start(&mut self, message: &Message) -> Option<String> {
        match message {
            Message::User(u) => {
                if let Some(c) = &u.custom {
                    // 원본 `#handleMessageStart`의 custom 갈래: 보이는(display) custom 메시지를 실행 중에 그린다(`btw-handoff`는 명령이 직접 그린다).
                    if c.display && c.custom_type == "skill-prompt" {
                        self.last_read_group = None;
                        self.add_skill_message(c.details.as_ref(), &user_text(&u.content));
                        self.record_visible_transcript_mutation();
                        (self.request)();
                    } else if c.display && c.custom_type == "async-result" {
                        self.last_read_group = None;
                        self.add_async_result_lines(c.details.as_ref());
                        self.record_visible_transcript_mutation();
                        (self.request)();
                    } else if c.display && c.custom_type != "btw-handoff" && !c.custom_type.starts_with("irc:") {
                        // 확장 `sendMessage` 같은 바깥 custom 메시지: 원본 `addMessageToChat`의 기본 갈래(`CustomMessageComponent`).
                        // `btw-handoff`는 명령이 직접 그리고, `irc:*`는 원본도 대화에 넣지 않는다.
                        self.last_read_group = None;
                        let content = serde_json::to_value(&u.content).unwrap_or(Value::Null);
                        self.rebuild_custom(&c.custom_type, &content, true, c.details.as_ref());
                        self.record_visible_transcript_mutation();
                        (self.request)();
                    }
                    return None;
                }
                self.last_read_group = None;
                let text = user_text(&u.content);
                let synthetic = u.synthetic == Some(true);
                if self.optimistic.as_deref() == Some(text.as_str()) {
                    self.optimistic = None;
                } else {
                    self.add_user_message(&user_display_text(&u.content), synthetic);
                    self.record_visible_transcript_mutation();
                }
                Some(text)
            }
            Message::Assistant(_) => {
                self.presentation = None;
                self.last_thinking_count = 0;
                self.last_read_group = None;
                let opts = AssistantMessageOptions { hide_thinking_block: self.hide_thinking, ..Default::default() };
                let mut c = AssistantMessageComponent::new(None, opts);
                let request = self.request.clone();
                c.set_on_visible_mutation(Some(Box::new(move || request())));
                let c = Rc::new(RefCell::new(c));
                self.record_visible_transcript_mutation();
                self.streaming = Some(c.clone());
                self.add(c);
                None
            }
            _ => None,
        }
    }

    fn on_message_update(&mut self, message: &Arc<AssistantMessage>, ev: &gjc_core::AssistantMessageEvent, hint: &str) {
        if self.streaming.is_none() {
            return;
        }
        self.streaming_message = Some((**message).clone());
        let is_text_delta = matches!(ev, gjc_core::AssistantMessageEvent::TextDelta { .. });
        if is_text_delta {
            self.presentation = Some(message.clone());
        } else {
            self.presentation = None;
            if let Some(c) = &self.streaming {
                c.borrow_mut().update_content(message, true);
            }
        }
        // 새 사고 블록이 시작되면 이어 묶던 read 묶음을 끊는다(원본 `#lastThinkingCount`).
        let thinking = message.content.iter().filter(|c| matches!(c, AssistantContent::Thinking(t) if !t.thinking.trim().is_empty())).count();
        if thinking > self.last_thinking_count {
            self.last_read_group = None;
            self.last_thinking_count = thinking;
        }
        for content in &message.content {
            let AssistantContent::ToolCall(call) = content else { continue };
            if call.name == "read" {
                // 대상 경로가 없는 read는 그리지 않고, 내부 URL read만 전체 도구 상자로 간다.
                if !read_args_have_target(&call.arguments) {
                    continue;
                }
                if !read_args_target_internal_url(&call.arguments) {
                    self.attach_read_call(&call.id, &call.arguments);
                    self.update_working_message_from_intent(call.intent.as_deref(), hint);
                    continue;
                }
            }
            if let Some(c) = self.pending_tools.get(&call.id) {
                c.update_args(&call.arguments, &call.id, (self.clock)());
            } else {
                self.make_tool(&call.id, &call.name, call.arguments.clone());
            }
            self.update_working_message_from_intent(call.intent.as_deref(), hint);
        }
        (self.request)();
        self.record_visible_transcript_mutation();
    }

    /// 상태줄 출력 속도(원본 `StatusLineComponent#getTokensPerSecond`): 스트리밍 중이면 그 메시지의 경과 시간으로,
    /// 끝난 메시지면 기록된 `duration`으로 잰다. `streaming`은 원본 `session.isStreaming`이다.
    pub fn tokens_per_second(&mut self, streaming: bool, now_ms: f64) -> Option<f64> {
        let Some(message) = self.streaming_message.as_ref().map(rate_input).or_else(|| self.last_rate_input.clone()) else {
            self.last_tokens_per_second = None;
            return None;
        };
        let timestamp = message.timestamp;
        if let Some(rate) = gjc_ui::status_line::token_rate::calculate_tokens_per_second(std::slice::from_ref(&message), streaming, now_ms) {
            self.last_tokens_per_second = Some((rate, timestamp));
            return Some(rate);
        }
        self.last_tokens_per_second.filter(|(_, ts)| *ts == timestamp).map(|(rate, _)| rate)
    }

    fn on_message_end(&mut self, message: &Message) {
        let Message::Assistant(a) = message else { return };
        self.last_rate_input = Some(rate_input(a));
        self.presentation = None;
        let Some(c) = self.streaming.take() else { return };
        let mut shown = a.clone();
        let silent = a.stop_reason == StopReason::Aborted && (self.silent_abort.get() || is_silent_abort(a.error_message.as_deref()));
        if silent {
            shown.stop_reason = StopReason::Stop;
            shown.error_message = Some(SILENT_ABORT_MARKER.to_string());
        }
        c.borrow_mut().update_content(&shown, false);
        if a.stop_reason != StopReason::Aborted && a.stop_reason != StopReason::Error {
            for t in self.pending_tools.values() {
                t.set_args_complete((self.clock)());
            }
        }
        c.borrow_mut().set_usage_info(a.usage.clone());
        self.last_assistant = Some(c);
        self.streaming_message = None;
        self.usage.input += a.usage.input as f64;
        self.usage.output += a.usage.output as f64;
        self.usage.cache_read += a.usage.cache_read as f64;
        self.usage.cache_write += a.usage.cache_write as f64;
        self.usage.cost += a.usage.cost.total;
        self.record_visible_transcript_mutation();
        (self.request)();
    }

    /// 세션 메시지로 대화를 통째로 다시 짓는다(원본 `rebuildInitialMessages`→`renderSessionContext`): 이어받기·트리 이동 뒤에 쓴다.
    /// 사용량 집계는 새 메시지 기준으로 다시 센다.
    /// 원본 `renderInitialMessages`→`renderSessionContext`: 세션의 화면 항목으로 대화를 통째로 다시 짓는다.
    pub fn rebuild(&mut self, items: &[DisplayItem]) {
        let empty = std::collections::HashSet::new();
        self.rebuild_with_branch(items, None, &empty);
    }

    /// Branch-aware rebuild (`#8227`): rebuilds the chat view from `items` and appends only the
    /// active branch's inline IRC observations (if any) from `irc_ledger`, excluding observations
    /// anchored on other branches.
    pub fn rebuild_with_branch(
        &mut self,
        items: &[DisplayItem],
        irc_ledger: Option<&super::irc_ledger::IrcObservationLedger>,
        branch_entry_ids: &std::collections::HashSet<String>,
    ) {
        self.container.borrow_mut().clear();
        self.streaming = None;
        self.streaming_message = None;
        self.presentation = None;
        self.pending_tools.clear();
        self.background_tool_ids.clear();
        self.all_tools.clear();
        self.skill_messages.clear();
        self.last_read_group = None;
        self.read_call_args.clear();
        self.read_call_assistants.clear();
        self.last_assistant = None;
        self.last_status = None;
        self.last_intent = None;
        // 먼저 올린 내 입력의 표시(`optimistic`)는 두다: 원본 `rebuildChatFromMessages`도 `optimisticUserMessageSignature`를 지우지 않는다.
        // 그래서 프롬프트 앞 자동 인계가 대화를 다시 그리면 그 프롬프트는 화면에서 사라지고, 뒤이은 `message_start`도 다시 붙이지 않는다
        // (실측 `parity/tui_handoff_probe.py` `HANDOFF_PROBE_PRE=1`).
        self.turn_anchor_ids.clear();
        self.usage = Default::default();
        self.last_rate_input = None;
        // 원본은 압축 요약을 맨 아래로 미룬다(스크롤한 뒤 보이게).
        let mut deferred: Vec<&DisplayItem> = Vec::new();
        for item in items {
            match item {
                DisplayItem::Message { message: m, entry_id } => self.rebuild_message(m, entry_id.as_deref()),
                DisplayItem::CompactionSummary { .. } => deferred.push(item),
                DisplayItem::BashExecution(v) => self.rebuild_bash(v),
                DisplayItem::Custom { custom_type, content, display, details } => {
                    if !custom_type.starts_with("irc:") {
                        self.rebuild_custom(custom_type, content, *display, details.as_ref());
                    }
                }
                DisplayItem::BranchSummary { summary } => {
                    let mut c = BranchSummaryMessageComponent::new(BranchSummaryMessage { summary: summary.clone() });
                    c.set_expanded(self.tool_output_expanded);
                    self.add(Rc::new(RefCell::new(Spacer::new(1))));
                    self.add(Rc::new(RefCell::new(c)));
                }
            }
        }
        if let Some(ledger) = irc_ledger {
            let now = epoch_ms();
            let persisted_obs_ids: std::collections::HashSet<String> = items
                .iter()
                .filter_map(|item| match item {
                    DisplayItem::Custom { custom_type, details, .. }
                        if custom_type.starts_with("irc:") =>
                    {
                        details
                            .as_ref()
                            .and_then(|d| d.get("observationId"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    }
                    _ => None,
                })
                .collect();
            for rec in ledger.get_branch_inline_projection(now, branch_entry_ids, &persisted_obs_ids) {
                let text = rec.message.text.trim();
                if !text.is_empty() {
                    let line = format!("[irc] {}: {}", rec.message.from, text);
                    self.add(Rc::new(RefCell::new(Text::new(theme().fg(ThemeColor::Dim, &line), 1, 0, None))));
                }
            }
        }
        for item in deferred {
            if let DisplayItem::CompactionSummary { summary, short_summary, tokens_before } = item {
                self.compaction_summary(summary, short_summary.as_deref(), *tokens_before);
            }
        }
        self.pending_tools.clear();
        self.last_read_group = None;
        (self.request)();
    }

    /// 원본 `addMessageToChat`의 `bashExecution` 갈래: 기록된 출력으로 완료된 블록을 다시 만든다.
    fn rebuild_bash(&mut self, v: &Value) {
        let env = |k: &str| std::env::var(k).ok();
        let now = (self.clock)();
        let command = v.get("command").and_then(Value::as_str).unwrap_or("");
        let exclude = v.get("excludeFromContext").and_then(Value::as_bool).unwrap_or(false);
        let mut c = BashExecutionComponent::new(command, self.scheduler.clone(), self.request.clone(), exclude, &env, now);
        if let Some(output) = v.get("output").and_then(Value::as_str).filter(|o| !o.is_empty()) {
            c.append_output(output, now);
        }
        let truncation = v.get("meta").and_then(|m| serde_json::from_value::<gjc_tools::meta::OutputMeta>(m.clone()).ok()).and_then(|m| m.truncation);
        let exit_code = v.get("exitCode").and_then(Value::as_i64);
        let cancelled = v.get("cancelled").and_then(Value::as_bool).unwrap_or(false);
        c.set_complete(exit_code, cancelled, None, v.get("signal").and_then(Value::as_str), truncation);
        self.add(Rc::new(RefCell::new(c)));
    }

    /// 원본 `addMessageToChat`의 `custom`·`hookMessage` 갈래(`display`인 것만 그린다).
    /// 이식하지 않은 갈래: IRC 관찰은 일반 `CustomMessageComponent`로 그린다.
    pub(super) fn rebuild_custom(&mut self, custom_type: &str, content: &Value, display: bool, details: Option<&Value>) {
        if !display {
            return;
        }
        let t = theme();
        let field = |k: &str| details.and_then(|d| d.get(k));
        match custom_type {
            "async-result" => {
                self.add_async_result_lines(details);
            }
            "skill-prompt" => {
                let text = match content {
                    Value::String(s) => s.clone(),
                    Value::Array(blocks) => blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
                    _ => String::new(),
                };
                self.add_skill_message(details, &text);
            }
            "btw-handoff" => {
                let count = field("exchangeCount").and_then(Value::as_u64);
                let label = count.map_or(String::new(), |n| format!(" ({n} {})", if n == 1 { "exchange" } else { "exchanges" }));
                self.add(Rc::new(RefCell::new(Spacer::new(1))));
                let line = format!("{}{}", t.fg(ThemeColor::Accent, "Handed off /btw side chat"), t.fg(ThemeColor::Dim, &label));
                self.add(Rc::new(RefCell::new(Text::new(line, 1, 0, None))));
            }
            "subagent:steer" | "subagent:steer:relay" => {
                let s = |k: &str| field(k).and_then(Value::as_str);
                let header = format!("[Steer {}] {} ⇨ {}", s("state").unwrap_or("queued"), s("from").unwrap_or("?"), s("to").unwrap_or("?"));
                self.add(Rc::new(RefCell::new(Text::new(t.fg(ThemeColor::Accent, &header), 1, 0, None))));
                if let Some(body) = s("body").filter(|b| !b.is_empty()) {
                    for line in body.split('\n') {
                        self.add(Rc::new(RefCell::new(Text::new(t.fg(ThemeColor::Muted, &format!("  {line}")), 0, 0, None))));
                    }
                }
            }
            _ => {
                let content = match content {
                    Value::String(s) => FramedContent::Text(s.clone()),
                    Value::Array(blocks) => FramedContent::Blocks(
                        blocks.iter().map(|b| (b.get("type").and_then(Value::as_str).unwrap_or("").to_string(), b.get("text").and_then(Value::as_str).map(str::to_string))).collect(),
                    ),
                    _ => FramedContent::Text(String::new()),
                };
                let mut c = CustomMessageComponent::new(FramedMessage { custom_type: custom_type.to_string(), content }, None);
                c.set_expanded(self.tool_output_expanded);
                self.add(Rc::new(RefCell::new(c)));
            }
        }
    }

    /// 원본 `addCustomMessageToChat`의 `async-result` 갈래: `✔ Background job completed [type] id (duration)`을 작업마다 한 줄씩 낸다.
    fn add_async_result_lines(&mut self, details: Option<&Value>) {
        let t = theme();
        let single = details.map(|d| vec![d.clone()]).unwrap_or_else(|| vec![Value::Null]);
        let jobs = details.and_then(|d| d.get("jobs")).and_then(Value::as_array).filter(|j| !j.is_empty()).cloned().unwrap_or(single);
        for job in jobs {
            let id = job.get("jobId").and_then(Value::as_str).unwrap_or("unknown");
            let type_label = job.get("type").and_then(Value::as_str).map_or("[job]".to_string(), |ty| format!("[{ty}]"));
            let mut parts = vec![
                t.fg(ThemeColor::Success, &format!("{} Background job completed", t.status().success)),
                t.fg(ThemeColor::Dim, &type_label),
                t.fg(ThemeColor::Accent, id),
            ];
            if let Some(ms) = job.get("durationMs").and_then(Value::as_f64) {
                parts.push(t.fg(ThemeColor::Dim, &format!("({})", gjc_ui::js::format_duration(ms))));
            }
            self.add(Rc::new(RefCell::new(Text::new(parts.join(" "), 1, 0, None))));
        }
    }

    /// 원본 `SkillMessageComponent`(`details`의 name·args·path·lineCount).
    fn add_skill_message(&mut self, details: Option<&Value>, text: &str) {
        let s = |k: &str| details.and_then(|d| d.get(k)).and_then(Value::as_str).map(str::to_string);
        let view = SkillPromptView { name: s("name"), args: s("args"), path: s("path"), line_count: details.and_then(|d| d.get("lineCount")).and_then(Value::as_f64), text: text.to_string() };
        let mut c = SkillMessageComponent::new(view);
        c.set_expanded(self.tool_output_expanded);
        let c = Rc::new(RefCell::new(c));
        self.skill_messages.push(c.clone());
        self.add(c);
    }

    /// 원본 `renderSessionContext`의 메시지 한 개(user·assistant·toolResult).
    fn rebuild_message(&mut self, m: &Message, entry_id: Option<&str>) {
            match m {
                Message::User(u) => {
                    // 원본 `renderSessionContext`의 user 갈래: 세션 엔트리 id로 `user:entry:` 앵커를 단다(낙관이 아니라 항상 다시 그린다).
                    if u.custom.is_some() {
                        self.on_message_start(m);
                        return;
                    }
                    self.last_read_group = None;
                    let synthetic = u.synthetic == Some(true);
                    self.add_user_message_anchored(&user_display_text(&u.content), synthetic, entry_id);
                }
                Message::Assistant(a) => {
                    self.on_message_start(m);
                    let error_stop = (a.stop_reason == StopReason::Aborted && !is_silent_abort(a.error_message.as_deref())) || a.stop_reason == StopReason::Error;
                    for content in &a.content {
                        let AssistantContent::ToolCall(call) = content else { continue };
                        if Self::is_grouped_read(&call.name, &call.arguments) {
                            if error_stop {
                                // 중단·오류로 끝난 메시지의 read는 바로 오류 항목으로 묶는다.
                                let group = self.get_read_group();
                                group.borrow_mut().update_args(&call.arguments, &call.id);
                                let text = a.error_message.clone().filter(|e| !e.is_empty()).unwrap_or_else(|| if a.stop_reason == StopReason::Aborted { "Operation aborted".into() } else { "Error".into() });
                                let view = ToolResultView { content: vec![gjc_core::message::UserContentBlock::text(text)], details: None, is_error: true };
                                group.borrow_mut().update_result(&view, false, &call.id);
                            } else {
                                self.track_read_call(&call.id, &call.arguments);
                            }
                            continue;
                        }
                        self.make_tool(&call.id, &call.name, call.arguments.clone());
                    }
                    self.on_message_end(m);
                    // 원본은 어시스턴트 메시지마다 묶음을 끊고, 묶음은 첫 read 결과가 올 때 만든다.
                    self.last_read_group = None;
                }
                Message::ToolResult(r) => {
                    let view = ToolResultView { content: r.content.clone(), details: r.details.clone(), is_error: r.is_error };
                    let grouped = r.tool_name == "read" && !matches!(self.pending_tools.get(&r.tool_call_id), Some(ToolHandle::Exec(_)));
                    if grouped {
                        let images: Vec<gjc_core::message::ImageContent> = r.content.iter().filter_map(|b| match b {
                            gjc_core::message::UserContentBlock::Image(i) => Some(i.clone()),
                            _ => None,
                        }).collect();
                        let assistant = self.read_call_assistants.get(&r.tool_call_id).cloned();
                        if let (false, Some(a)) = (images.is_empty(), assistant) {
                            a.borrow_mut().set_tool_result_images(&r.tool_call_id, &images);
                            if !r.content.iter().any(|b| matches!(b, gjc_core::message::UserContentBlock::Text(_))) {
                                self.read_call_args.remove(&r.tool_call_id);
                                self.read_call_assistants.remove(&r.tool_call_id);
                                return;
                            }
                        }
                        let handle = match self.pending_tools.get(&r.tool_call_id) {
                            Some(h) => h.clone(),
                            None => {
                                let group = self.get_read_group();
                                if let Some(args) = self.read_call_args.get(&r.tool_call_id) {
                                    group.borrow_mut().update_args(args, &r.tool_call_id);
                                }
                                ToolHandle::Group(group)
                            }
                        };
                        handle.update_result(view, false, &r.tool_call_id, (self.clock)());
                        self.pending_tools.remove(&r.tool_call_id);
                        self.read_call_args.remove(&r.tool_call_id);
                        self.read_call_assistants.remove(&r.tool_call_id);
                    } else if let Some(c) = self.pending_tools.remove(&r.tool_call_id) {
                        c.update_result(view, false, &r.tool_call_id, (self.clock)());
                    }
                }
                Message::Developer(_) => {}
            }
    }

    /// 자동 압축이 끝났을 때 요약 상자를 낸다.
    pub fn compaction_summary(&mut self, summary: &str, short: Option<&str>, tokens_before: u64) {
        let msg = CompactionSummaryMessage { summary: summary.to_string(), short_summary: short.map(str::to_string), tokens_before };
        let mut c = CompactionSummaryMessageComponent::new(msg);
        c.set_expanded(self.tool_output_expanded);
        self.add(Rc::new(RefCell::new(Spacer::new(1))));
        self.add(Rc::new(RefCell::new(c)));
    }

    /// 원본 `toggleThinkingBlockVisibility`의 화면 몸: 숨김 여부를 바꾸고 세션 항목으로 대화를 다시 짓는다(`rebuildChatFromMessages`).
    /// 스트리밍 중이면 원본처럼 도는 어시스턴트 컴포넌트를 떼어 두었다가 새 숨김 값으로 다시 그려 맨 끝에 붙인다.
    pub fn set_hide_thinking_and_rebuild(&mut self, hide: bool, items: &[DisplayItem]) {
        self.hide_thinking = hide;
        let streaming = self.streaming.take();
        let streaming_message = self.streaming_message.take();
        let pending = std::mem::take(&mut self.pending_tools);
        self.rebuild(items);
        self.pending_tools = pending;
        if let (Some(c), Some(message)) = (streaming, streaming_message) {
            {
                let mut c = c.borrow_mut();
                c.set_hide_thinking_block(hide);
                c.update_content(&message, true);
            }
            self.streaming = Some(c.clone());
            self.streaming_message = Some(message);
            self.add(c);
        }
    }
}

fn result_view(v: &Value, is_error: bool) -> ToolResultView {
    let content = v.get("content").and_then(|c| serde_json::from_value(c.clone()).ok()).unwrap_or_default();
    ToolResultView { content, details: v.get("details").cloned(), is_error }
}

impl Component for Chat {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.borrow_mut().render(width)
    }
}

/// 출력 속도 계산에 쓰는 어시스턴트 메시지 값(원본 `calculateTokensPerSecond`가 읽는 `timestamp`·`duration`·`usage.output`).
fn rate_input(a: &AssistantMessage) -> gjc_ui::status_line::token_rate::RateMessage {
    gjc_ui::status_line::token_rate::RateMessage {
        role: Some("assistant".to_string()),
        timestamp: Some(a.timestamp as f64),
        duration: a.duration.map(|d| d as f64),
        output: Some(a.usage.output as f64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_markers_follow_unreferenced_images() {
        // 이미지가 없으면 글 그대로, 글이 비면 표지만.
        assert_eq!(with_image_markers("hi", &[]), "hi");
        assert_eq!(with_image_markers("", &["image/png"]), "[image: image/png]");
        // 번호가 모두 이미지 안이면 번호로 가리킨다: 둘째만 가리켜 첫째·셋째에 표지.
        assert_eq!(with_image_markers("see [image 2] [image 2]", &["image/png", "image/jpeg", "image/gif"]), "see [image 2] [image 2]\n\n[image: image/png] [image: image/gif]");
        // 이미지 수를 넘는 번호가 있으면 가리킨 수만큼 앞에서 뺀다. `[image 0]`은 참조가 아니다.
        assert_eq!(with_image_markers("[image 7] [image 0]", &["image/png", "image/webp"]), "[image 7] [image 0]\n\n[image: image/webp]");
    }

    fn chat() -> (Chat, Rc<RefCell<Container>>) {
        gjc_ui::theme_state::init_theme(false, None, None, None, None, false);
        let container = Rc::new(RefCell::new(Container::new()));
        let c = Chat::new(container.clone(), Rc::new(RefCell::new(AnimationScheduler::new())), Rc::new(|| {}), Rc::new(|| 0), "/w", "/h", false);
        (c, container)
    }

    /// 줄들에서 CSI·OSC 제어열을 걷어 낸 글.
    fn plain(lines: Vec<String>) -> String {
        let mut out = String::new();
        for line in lines {
            let mut chars = line.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch != '\u{1b}' {
                    out.push(ch);
                    continue;
                }
                match chars.next() {
                    Some('[') => while chars.next().is_some_and(|c| !c.is_ascii_alphabetic()) {},
                    Some(']') => while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    },
                    _ => {}
                }
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn 다시_그리기는_bash_기록을_블록으로_그리고_압축_요약을_맨_아래로_미룬다() {
        let (mut c, container) = chat();
        let bash: Value = serde_json::json!({"role": "bashExecution", "command": "seq 1 3", "output": "1\n2\n3", "exitCode": 2, "cancelled": false, "excludeFromContext": true});
        c.rebuild(&[
            DisplayItem::CompactionSummary { summary: "요약".into(), short_summary: None, tokens_before: 14752 },
            DisplayItem::Message { message: Message::user_text("질문"), entry_id: None },
            DisplayItem::BashExecution(bash),
            DisplayItem::Custom { custom_type: "hidden".into(), content: Value::String("안 보임".into()), display: false, details: None },
            DisplayItem::Custom { custom_type: "async-result".into(), content: Value::Null, display: true, details: Some(serde_json::json!({"jobId": "j1", "type": "bash", "durationMs": 1500})) },
            DisplayItem::BranchSummary { summary: "가지 요약".into() },
        ]);
        let text = plain(container.borrow_mut().render(80));
        let pos = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{needle:?} 없음:\n{text}"));
        assert!(pos("질문") < pos("seq 1 3"), "{text}");
        assert!(text.contains("no context"), "{text}");
        assert!(pos("Background job completed [bash] j1 (1.5s)") > pos("seq 1 3"), "{text}");
        assert!(pos("Compacted from 14,752 tokens") > pos("Background job completed"), "압축 요약은 맨 아래:\n{text}");
        assert!(!text.contains("안 보임"), "{text}");
        assert!(text.contains("exit") || text.contains("Exit"), "종료 코드 꼬리:\n{text}");
    }

    #[test]
    fn rebuild_with_branch_filters_off_branch_irc_observations() {
        let (mut c, container) = chat();
        let mut ledger = super::super::irc_ledger::IrcObservationLedger::new();
        let now = epoch_ms();
        ledger.observe(
            super::super::irc_ledger::ParsedIrcMessage {
                observation_id: "obs-on".into(),
                from: "alice".into(),
                to: "all".into(),
                text: "on-branch note".into(),
                kind: "chat".into(),
                timestamp_ms: now,
            },
            false,
            Some("entry-active".into()),
            now,
        );
        ledger.observe(
            super::super::irc_ledger::ParsedIrcMessage {
                observation_id: "obs-off".into(),
                from: "bob".into(),
                to: "all".into(),
                text: "off-branch note".into(),
                kind: "chat".into(),
                timestamp_ms: now,
            },
            false,
            Some("entry-other".into()),
            now,
        );
        let active: std::collections::HashSet<String> = ["entry-active".to_string()].into_iter().collect();
        c.rebuild_with_branch(
            &[DisplayItem::Message { message: Message::user_text("hi"), entry_id: Some("entry-active".into()) }],
            Some(&ledger),
            &active,
        );
        let rendered = plain(container.borrow_mut().render(80));
        assert!(rendered.contains("on-branch note"), "{rendered}");
        assert!(!rendered.contains("off-branch note"), "{rendered}");
    }
}

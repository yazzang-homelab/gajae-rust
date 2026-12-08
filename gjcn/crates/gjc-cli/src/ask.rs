//! `ask` 도구와 대기 중인 질문의 등록부. 세션 호스트의 `ask.requests.list`·`ask.answer`가 이 등록부를 읽고 답한다.
//!
//! 원본 근거
//! - `tools/ask.ts`: 도구 정의(이름·요약·`loadMode: "discoverable"`), 질문 하나씩 고르는 흐름(`askSingleQuestion`·`askQuestion`),
//!   결과 글(`formatQuestionResult`와 단일 질문의 `User selected: …`), 원격 요청 모양(`activeRemoteRequest`·`onRemoteState`),
//!   `askRemoteControls`, 전이 정산(`other_transition`·`toggle`·`empty_navigation`), 헤드리스 답 기한(`GJC_ASK_ANSWER_DEADLINE_MS`).
//! - `tools/pending-asks.ts`: 대기 질문의 모양(`questionId`·`id`·`sessionId`·`answerSchema`), 요청 하나마다 새 `id`,
//!   `answerPendingAsk`의 검사 차례(없는 id → `stale_request`, 객체가 아닌 답 → `invalid_input` "Expected a typed ask interaction.",
//!   스키마에 안 맞는 답 → `invalid_input` "Answer does not match the pending request's answerSchema.").
//! - `tools/ask-contract.ts`: 질문 본문이 공백뿐이면 안 되고, 선택지 라벨이 "기타(직접 입력)" 칸을 흉내 내면 안 된다.
//! - `tools/descriptors.ts` 330: `ask`는 UI가 있거나 워크플로 게이트가 있어야 만들어진다.
//!
//! 원본은 TUI의 선택창과 원격 답이 겨루는 구조다. 헤드리스 호스트에는 선택창이 없어 원격(`ask.answer`)만이 답하고, 대화형 TUI는
//! `interactive/ask_ui.rs`의 선택창이 같은 등록부(`local_view`·`answer`·`local_*`)로 답한다(먼저 온 유효한 답이 이긴다). 그래서 질문 흐름
//! (선택 → 기타 입력 → 다음 질문)을 등록부 안의 상태 기계로 두고, 답이 오는 순간 같은 잠금 안에서 정산하고 다음 요청을 올린다.
//! 로컬 선택창이 있으면(`set_local_ui`) 원격의 취소 신호는 실행을 멈추지 않고 무시된다(원본 `!extensionUi`일 때만 `abort`).
//! 정산 종류(`commit`·`resolve_without_commit`)는 원본이 답을 분류한 결과와 같고, 응답은 그 자리에서 나간다.
//!
//! 심화 면접 라운드 기록(원본 `#recordDeepInterviewRound`): `deepInterview` 메타가 붙은 질문의 답은 심화 면접 단계일 때
//! `workflow_state::di_record`로 상태에 적는다. 의도 계약·검토 질문의 기록 실패만 도구 실패가 되고, 나머지는 조용히 넘긴다.
//!
//! 실행 승인 기록(원본 `#recordDeepInterviewExecutionApproval`): 실행 승인 게이트(`deep-interview`/`execution`, `ralplan`/`approval`)
//! 질문은 열기 전에 게시물을 붙잡고, 답이 ultragoal 실행이면 `workflow_state::exec_approval`로 승인 기록을 남긴다(다른 답이면 거둔다).
//!
//! 원본과 다른 점(미구현)
//! - 결정화(Crystal) 계보의 실행 승인 기록(`recordDeepInterviewExecutionApproval`): 그 계보에서 실행을 고르면 도구 오류로 끝난다.
//! - 라운드·승인 기록은 질문마다가 아니라 도구가 끝난 뒤 질문 차례로 한다.
//! - `ask.timeout` 설정(초 단위 자동 선택)과 `ask.notify` 터미널 알림·`notifications.bellOnAsk` 벨.
//! - 도구 인자 검사 실패는 `failureKind: "execution"`으로 나간다(원본은 `argument_validation`). 문구는 같다.

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

/// 원본 `OTHER_OPTION`.
pub const OTHER_OPTION: &str = "Other (type your own)";
/// 원본 `ASK_CLARIFICATION_OPTION`.
pub const CLARIFICATION_OPTION: &str = "Ask about these choices";
/// 원본 `MAX_USER_RESPONSE_LENGTH`: 심화 면접 질문의 직접 입력 글자 수 한도.
const MAX_USER_RESPONSE_LENGTH: usize = 10_000;

use gjc_ui::deep_interview as deep;

#[path = "ask_contract.rs"]
mod contract;
#[path = "ask_gates.rs"]
pub(crate) mod gates;
/// 원본 `GJC_ASK_ANSWER_DEADLINE_MS_ENV`.
const DEADLINE_ENV: &str = "GJC_ASK_ANSWER_DEADLINE_MS";
/// 원본 `MAX_ASK_ANSWER_DEADLINE_MS`.
const MAX_DEADLINE_MS: u64 = 2_147_483_647;
const NAVIGATION_FORWARD: &str = "navigation_forward";
const DESCRIPTION: &str = include_str!("../prompts/ask.md");
const PARAMETERS: &str = include_str!("../prompts/ask-parameters.json");
const PARAMETERS_TOPOLOGY: &str = include_str!("../prompts/ask-parameters-topology.json");
const PARAMETERS_POST_TOPOLOGY: &str = include_str!("../prompts/ask-parameters-post-topology.json");
const ABORTED: &str = "Tool execution was aborted.";

/// 오류 코드가 붙은 거절. 제어 응답의 `error`가 된다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskError {
    pub code: &'static str,
    pub message: String,
}

fn failure(code: &'static str, message: &str) -> AskError {
    AskError { code, message: message.into() }
}

struct Question {
    id: String,
    text: String,
    options: Vec<String>,
    multi: bool,
    recommended: Option<usize>,
    /// 심화 면접 질문이라 선택지에 번호를 붙이고 "Ask about these choices" 되묻기 선택지를 둔다(원본 `shouldNumberOptions`).
    numbered: bool,
    /// 선택창에 보일 질문 글(심화 면접 질문은 짧은 제목으로 바뀐다. 원본 `displayQuestion`).
    display_text: String,
    /// 시간이 다 돼도 저절로 고르지 않는 질문(원본 `autoSelectOnTimeout`이 거짓: 의도 계약·검토, 질문이 아닌 워크플로 게이트).
    no_auto_select: bool,
    /// 도구 인자의 `deepInterview` 메타(워크플로 게이트의 단계 상태가 된다).
    deep: Option<Value>,
    /// 도구 인자의 `workflowGate`의 (stage, kind).
    gate: Option<(String, String)>,
}

use gjc_ui::deep_interview::format_numbered_option_label as format_numbered;

impl Question {
    /// 선택창과 원격 요청에 보이는 선택지 글(번호가 붙을 수 있다).
    fn labels(&self) -> Vec<String> {
        if self.numbered { self.options.iter().enumerate().map(|(i, o)| format_numbered(o, i)).collect() } else { self.options.clone() }
    }

    fn other_label(&self) -> String {
        if self.numbered { format_numbered(OTHER_OPTION, self.options.len()) } else { OTHER_OPTION.to_string() }
    }

    fn clarification_label(&self) -> Option<String> {
        self.numbered.then(|| format_numbered(CLARIFICATION_OPTION, self.options.len() + 1))
    }

    /// 보이는 글이 가리키는 선택지 번호.
    fn index_of(&self, display: &str) -> Option<usize> {
        self.labels().iter().position(|l| l == display)
    }
}

/// 질문 하나의 결과(원본 `QuestionResult`).
struct Outcome {
    selected: Vec<String>,
    custom: Option<String>,
    /// 되묻기 질문(원본 `clarificationQuestion`).
    clarification: Option<String>,
    /// 선택창 시간 제한 만료 여부(원본 `timedOut`).
    timed_out: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Selector,
    Editor,
    /// 되묻기 입력(원본 `clarification_editor`).
    Clarify,
}

struct Flow {
    questions: Vec<Question>,
    /// 질문마다 미리 뽑아 두는 논리 id(원본 `logicalQuestionIds`): 선택창과 입력창을 오가도 그대로다.
    question_ids: Vec<String>,
    index: usize,
    step: Step,
    selected: Vec<String>,
    /// 질문 차례대로 지금까지 낸 결과(원본 `resultsByIndex`). 앞 질문으로 돌아가면 이 값이 처음 고른 것으로 다시 올라온다.
    outcomes: Vec<Option<Outcome>>,
    /// 복수 선택에서 마지막으로 토글한 선택지 번호(원본 `cursorIndex`: 토글 뒤 새 선택창의 커서 자리).
    toggled: Option<usize>,
    /// 지금 올라 있는 요청의 id. 요청이 바뀔 때마다 새로 뽑는다(원본 `install`).
    request_id: String,
    done: Option<oneshot::Sender<ToolResult>>,
    key: u64,
    /// 로컬 선택창 전용 여부(인간 차단 질문: 원격 `list`/`answer`/`cancel`에 노출하지 않는다).
    local_only: bool,
    /// 검증된 `human_blocked` 승인으로 열린 질문 여부(시간 초과 시 자동 선택 대신 무응답 반환).
    human_blocked: bool,
    /// 원격 답 쪽이 질문을 닫았다는 신호(원본 `throwRemoteCancellation`).
    remote_cancel: Arc<tokio::sync::Notify>,
    /// 로컬 선택창에서 Esc로 질문을 닫았다는 신호(원본 `Ask tool was cancelled by the user`).
    local_cancel: Arc<tokio::sync::Notify>,
}

/// 로컬 선택창이 그리는 요청 하나(원본 `askSingleQuestion`이 `ui.select`에 넘기는 인자와 `askQuestion`의 진행 표시).
pub struct LocalView {
    pub request_id: String,
    /// 질문 하나(도구 호출 하나)마다 다른 값. 새 질문이 올라왔는지 알아보는 데 쓴다.
    pub flow_key: u64,
    /// 선택창 제목(심화 면접 질문은 짧은 제목으로 바뀐 글).
    pub question: String,
    /// 보이는 선택지 글(심화 면접 질문은 번호가 붙는다).
    pub options: Vec<String>,
    /// 선택지 목록 끝의 "기타" 칸 글.
    pub other_label: String,
    /// 심화 면접 질문에만 있는 "Ask about these choices" 칸 글.
    pub clarification_label: Option<String>,
    pub multi: bool,
    pub recommended: Option<usize>,
    /// 지금 고른 선택지의 보이는 글.
    pub selected: Vec<String>,
    /// 입력 단계(기타 또는 되묻기)이면 어느 쪽인가.
    pub input: Option<LocalInput>,
    /// 질문이 여럿이면 (지금 차례(1부터), 전체). 이때만 선택창에 ←/→ 이동이 생긴다(원본 `navigation`).
    pub progress: Option<(usize, usize)>,
    /// 선택창이 처음 올라설 목록 자리(기타·완료 칸 앞의 선택지 번호 기준).
    pub cursor: usize,
}

/// 선택창의 인라인 입력 종류(원본 `custom_editor`·`clarification_editor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalInput {
    Custom,
    Clarification,
}

/// 시간 제한이 다 됐을 때 선택창이 고른 줄(원본 `onTimeout` 뒤 현재 선택지를 고르는 호출).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimedChoice {
    /// 선택지(보이는 글).
    Option(String),
    /// "Done selecting" 칸.
    Done,
    /// 기타·되묻기 칸.
    Input,
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// JS `/\S/u`: 공백이 아닌 글자가 하나라도 있는가(JS의 공백에는 BOM도 든다).
fn has_non_space(text: &str) -> bool {
    text.chars().any(|c| !(c.is_whitespace() || c == '\u{feff}'))
}

/// 원본 `validRecommendedIndex`.
fn valid_recommended(recommended: Option<f64>, count: usize) -> Option<usize> {
    let r = recommended?;
    (count > 1 && r.is_finite() && r.fract() == 0.0 && r >= 0.0 && r < count as f64).then_some(r as usize)
}

impl Flow {
    fn question(&self) -> &Question {
        &self.questions[self.index]
    }

    fn prior(&self) -> Option<&Outcome> {
        self.outcomes.get(self.index).and_then(Option::as_ref)
    }

    /// 지금 질문을 지금 상태로 마친 결과(원본 `askSingleQuestion`이 `navigation`과 함께 돌려주는 값): 복수 선택은 지금 고른 것, 다시 들른
    /// 질문의 직접 입력은 그대로 이어진다. 한 개 고르는 질문은 앞서 낸 결과(없으면 빈 것)다.
    fn leave_current(&mut self) -> Outcome {
        let custom = self.prior().and_then(|o| o.custom.clone());
        if self.question().multi {
            Outcome { selected: std::mem::take(&mut self.selected), custom, clarification: None, timed_out: false }
        } else {
            let selected = self.prior().map(|o| o.selected.clone()).unwrap_or_default();
            Outcome { selected, custom, clarification: None, timed_out: false }
        }
    }

    /// 선택창 단계의 선택지 전부(선택지·기타·되묻기 순서; 원본 `remoteSelectorOptions`).
    fn selector_options(&self) -> Vec<String> {
        let q = self.question();
        let mut options = q.labels();
        options.push(q.other_label());
        options.extend(q.clarification_label());
        options
    }

    /// 지금 고른 것을 보이는 글로(원본의 선택지 번호가 붙은 글).
    fn selected_display(&self) -> Vec<String> {
        let q = self.question();
        let labels = q.labels();
        self.selected.iter().map(|s| q.options.iter().position(|o| o == s).map_or_else(|| s.clone(), |at| labels[at].clone())).collect()
    }

    /// 심화 면접 질문의 직접 입력 글자 수 한도(원본 `assertDeepInterviewInputWithinLimit`; NFC 기준 글자 수).
    fn within_limit(&self, text: &str) -> bool {
        !self.question().numbered || unicode_normalization::UnicodeNormalization::nfc(text).count() <= MAX_USER_RESPONSE_LENGTH
    }

    /// 원본 `askRemoteControls`: 여러 개를 고르는 질문에만 앞으로 가기 하나가 있다.
    fn forward_control(&self) -> Option<(&'static str, bool)> {
        let q = self.question();
        if self.step != Step::Selector || !q.multi {
            return None;
        }
        let count = self.questions.len();
        let label = if count > 1 && self.index != count - 1 { "Next" } else { "Done" };
        Some((label, count > 1 || !self.selected.is_empty()))
    }

    /// 원본 `activeRemoteRequest`와 `pending-asks.ts`가 덧붙이는 칸(키 차례까지 같다).
    fn request(&self, session_id: &str) -> Value {
        let q = self.question();
        let mut request = Map::new();
        request.insert("question".into(), json!(q.display_text));
        let selector = self.step == Step::Selector;
        let options: Vec<String> = if selector { self.selector_options() } else { Vec::new() };
        request.insert("options".into(), json!(options));
        request.insert("interaction".into(), json!(match self.step {
            Step::Selector => "selector",
            Step::Editor => "custom_editor",
            Step::Clarify => "clarification_editor",
        }));
        if selector {
            if let Some(index) = valid_recommended(q.recommended.map(|r| r as f64), q.options.len()) {
                request.insert("recommendedIndex".into(), json!(index));
            }
            request.insert("transitionCount".into(), json!(if q.numbered { 2 } else { 1 }));
        }
        request.insert("multi".into(), json!(q.multi));
        request.insert("selectedOptions".into(), json!(self.selected_display()));
        let control = self.forward_control();
        request.insert(
            "controls".into(),
            match control {
                Some((label, enabled)) => json!([{"id": NAVIGATION_FORWARD, "kind": "navigation", "label": label, "enabled": enabled}]),
                None => json!([]),
            },
        );
        if !selector {
            let title = if self.step == Step::Clarify { "Ask a clarification question:" } else { "Enter your response:" };
            request.insert("editor".into(), json!({"title": title, "prefill": ""}));
        }
        request.insert("questionId".into(), json!(self.question_ids[self.index]));
        request.insert("id".into(), json!(self.request_id));
        request.insert("sessionId".into(), json!(session_id));
        let value_schema = if selector { json!({"type": "string", "enum": options}) } else { json!({"type": "string", "pattern": "\\S"}) };
        let mut variants = vec![json!({"type": "object", "additionalProperties": false, "required": ["kind", "value"], "properties": {"kind": {"const": "value"}, "value": value_schema}})];
        if let Some((_, true)) = control {
            variants.push(json!({"type": "object", "additionalProperties": false, "required": ["kind", "controlId"], "properties": {"kind": {"const": "control"}, "controlId": {"enum": [NAVIGATION_FORWARD]}}}));
        }
        request.insert("answerSchema".into(), json!({"oneOf": variants}));
        Value::Object(request)
    }

    /// 원본 `answerPendingAsk`의 답 모양 검사.
    fn answer_valid(&self, answer: &Map<String, Value>) -> bool {
        if answer.len() != 2 {
            return false;
        }
        match answer.get("kind").and_then(Value::as_str) {
            Some("value") => answer.get("value").and_then(Value::as_str).is_some_and(|v| match self.step {
                Step::Selector => self.selector_options().iter().any(|o| o == v),
                Step::Editor => has_non_space(v) && self.within_limit(v),
                Step::Clarify => has_non_space(v),
            }),
            Some("control") => matches!(self.forward_control(), Some((_, true))) && answer.get("controlId").and_then(Value::as_str) == Some(NAVIGATION_FORWARD),
            _ => false,
        }
    }

    /// 검사를 통과한 답을 반영하고 정산 종류를 돌려준다. 질문을 마쳤으면 다음 질문으로 넘기고, 마지막이면 결과를 낸다.
    fn apply(&mut self, answer: &Map<String, Value>) -> Value {
        let commit = || json!({"kind": "commit"});
        let without_commit = |reason: &str| json!({"kind": "resolve_without_commit", "reason": reason});
        if answer.get("kind").and_then(Value::as_str) == Some("control") {
            // 고른 것이 없으면 이 질문은 비운 채 넘어간다(원본 `empty_navigation`; 결과에는 `(cancelled)`로 적힌다).
            return self.forward();
        }
        let value = answer.get("value").and_then(Value::as_str).unwrap_or("").to_string();
        match self.step {
            Step::Editor => {
                let multi = self.question().multi;
                let selected = if multi { std::mem::take(&mut self.selected) } else { Vec::new() };
                self.advance(Outcome { selected, custom: Some(value), clarification: None, timed_out: false });
                commit()
            }
            // 되묻기 입력을 내면 선택 없이 이 질문이 끝난다(원본 `{ selectedOptions: [], clarificationQuestion }`).
            Step::Clarify => {
                self.advance(Outcome { selected: Vec::new(), custom: None, clarification: Some(value), timed_out: false });
                without_commit("clarification_submitted")
            }
            Step::Selector if value == self.question().other_label() => {
                self.step = Step::Editor;
                self.request_id = new_id();
                without_commit("other_transition")
            }
            Step::Selector if self.question().clarification_label().is_some_and(|l| l == value) => {
                self.step = Step::Clarify;
                self.request_id = new_id();
                without_commit("clarification_transition")
            }
            Step::Selector if self.question().multi => {
                let at = self.question().index_of(&value);
                self.toggled = at;
                let raw = at.map(|at| self.question().options[at].clone()).unwrap_or(value);
                match self.selected.iter().position(|s| *s == raw) {
                    Some(at) => {
                        self.selected.remove(at);
                    }
                    None => self.selected.push(raw),
                }
                self.request_id = new_id();
                without_commit("toggle")
            }
            Step::Selector => {
                let raw = self.question().index_of(&value).map(|at| self.question().options[at].clone()).unwrap_or(value);
                self.advance(Outcome { selected: vec![raw], custom: None, clarification: None, timed_out: false });
                commit()
            }
        }
    }

    /// 앞으로 가기(원격의 `navigation_forward`와 로컬 →): 지금 상태로 마치고 다음 질문으로. 정산은 고른 것이 있어야 `commit`이다.
    fn forward(&mut self) -> Value {
        let outcome = self.leave_current();
        let empty = outcome.selected.is_empty() && outcome.custom.as_deref().is_none_or(|c| c.trim().is_empty());
        self.advance(outcome);
        if empty { json!({"kind": "resolve_without_commit", "reason": "empty_navigation"}) } else { json!({"kind": "commit"}) }
    }

    /// 시간 제한 처리(`local_timeout`).
    fn time_out(&mut self, choice: &TimedChoice) {
        let q = self.question();
        let (multi, recommended, no_auto) = (q.multi, q.recommended, q.no_auto_select);
        let first = q.options.first().cloned();
        let recommended_label = recommended.and_then(|r| q.options.get(r).cloned());
        let picked = match choice {
            TimedChoice::Option(display) => q.index_of(display).map(|at| q.options[at].clone()),
            TimedChoice::Done | TimedChoice::Input => None,
        };
        let mut outcome = if multi {
            let mut outcome = self.leave_current();
            if let Some(raw) = picked {
                match outcome.selected.iter().position(|s| *s == raw) {
                    Some(at) => {
                        outcome.selected.remove(at);
                    }
                    None => outcome.selected.push(raw),
                }
            }
            outcome
        } else {
            let mut outcome = self.leave_current();
            if let Some(raw) = picked {
                outcome = Outcome { selected: vec![raw], custom: None, clarification: None, timed_out: true };
            }
            outcome
        };
        if no_auto {
            outcome = Outcome { selected: Vec::new(), custom: None, clarification: None, timed_out: true };
        } else if outcome.selected.is_empty() && outcome.custom.is_none() {
            outcome.selected = recommended_label.or(first).into_iter().collect();
        }
        outcome.timed_out = true;
        self.advance(outcome);
    }

    /// 앞 질문으로 돌아가기(로컬 ←; 원본 `back_navigation`). 지금 질문은 지금 상태로 남기고 앞 질문의 결과를 다시 연다.
    fn back(&mut self) {
        let outcome = self.leave_current();
        self.outcomes[self.index] = Some(outcome);
        self.index -= 1;
        self.reopen();
    }

    /// 질문을 새로 열 때의 상태: 선택창 단계, 앞서 고른 것(있으면), 새 요청 id.
    fn reopen(&mut self) {
        self.step = Step::Selector;
        self.selected = self.prior().map(|o| o.selected.clone()).unwrap_or_default();
        self.toggled = None;
        self.request_id = new_id();
    }

    fn advance(&mut self, outcome: Outcome) {
        self.outcomes[self.index] = Some(outcome);
        self.index += 1;
        if self.index < self.questions.len() {
            self.reopen();
        } else {
            self.step = Step::Selector;
            self.selected = Vec::new();
            self.request_id = new_id();
        }
        if self.index == self.questions.len()
            && let Some(done) = self.done.take()
        {
            // 받는 쪽이 사라졌으면 도구가 이미 끝난 것이다.
            let _ = done.send(self.result());
        }
    }

    fn finished(&self) -> bool {
        self.index >= self.questions.len()
    }

    /// 원본 `execute`의 끝: 질문이 하나면 `User selected: …`, 여럿이면 `User answers:` 줄들.
    fn result(&self) -> ToolResult {
        render_result(&self.questions, &self.outcomes, self.human_blocked)
    }
}

/// 질문 흐름이 끝났을 때의 도구 결과(질문이 하나면 `User selected: …`, 여럿이면 `User answers:` 줄들).
fn render_result(questions: &[Question], results: &[Option<Outcome>], human_blocked: bool) -> ToolResult {
    let detail = |q: &Question, o: &Outcome, with_id: bool| {
        let mut d = Map::new();
        if with_id {
            d.insert("id".into(), json!(q.id));
        }
        d.insert("question".into(), json!(q.text));
        d.insert("options".into(), json!(q.options));
        d.insert("multi".into(), json!(q.multi));
        d.insert("selectedOptions".into(), json!(o.selected));
        if let Some(custom) = &o.custom {
            d.insert("customInput".into(), json!(custom));
        }
        if let Some(clarification) = &o.clarification {
            d.insert("clarificationQuestion".into(), json!(clarification));
        }
        if !with_id && o.timed_out {
            d.insert("timedOut".into(), json!(true));
        }
        Value::Object(d)
    };
    let empty = Outcome { selected: Vec::new(), custom: None, clarification: None, timed_out: false };
    let outcomes: Vec<&Outcome> = results.iter().map(|o| o.as_ref().unwrap_or(&empty)).collect();
    if let ([q], [o]) = (questions, outcomes.as_slice()) {
        // 일반 질문은 시간 만료 시 자동 선택 결과를 유지한다(`79a9ae62e8`).
        // 인간 차단 질문은 사용자 직접 응답이 목적이므로 시간 만료를 무응답으로 다룬다.
        let unanswered = o.timed_out && human_blocked;
        let mut parts: Vec<String> = Vec::new();
        if let Some(clarification) = &o.clarification {
            parts.push(if clarification.contains('\n') {
                format!("User asked a clarification question about the choices:\n{}", clarification.split('\n').map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"))
            } else {
                format!("User asked a clarification question about the choices: {clarification}")
            });
        }
        if !o.selected.is_empty() && !unanswered {
            parts.push(format!("User selected: {}", if q.multi { o.selected.join(", ") } else { o.selected.first().cloned().unwrap_or_default() }));
        }
        if let Some(custom) = &o.custom {
            parts.push(if custom.contains('\n') {
                format!("User provided custom input:\n{}", custom.split('\n').map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"))
            } else {
                format!("User provided custom input: {custom}")
            });
        }
        let text = if !parts.is_empty() {
            parts.join("\n")
        } else if unanswered {
            "Ask timed out without user response".to_string()
        } else {
            "User cancelled the selection".to_string()
        };
        return ToolResult::text(text).with_details(detail(q, o, false));
    }
    let lines: Vec<String> = questions
        .iter()
        .zip(&outcomes)
        .map(|(q, o)| match &o.custom {
            _ if o.clarification.is_some() => format!("{}: clarification requested: {}", q.id, o.clarification.as_deref().unwrap_or("")),
            Some(custom) => format!("{}: \"{custom}\"", q.id),
            None if !o.selected.is_empty() => {
                if q.multi { format!("{}: [{}]", q.id, o.selected.join(", ")) } else { format!("{}: {}", q.id, o.selected[0]) }
            }
            None => format!("{}: (cancelled)", q.id),
        })
        .collect();
    let details: Vec<Value> = questions.iter().zip(&outcomes).map(|(q, o)| detail(q, o, true)).collect();
    ToolResult::text(format!("User answers:\n{}", lines.join("\n"))).with_details(json!({"results": details}))
}

/// 세션 하나의 대기 질문 등록부(원본 `pending-asks.ts`의 전역 `pending` 가운데 이 세션 몫).
pub struct PendingAsks {
    session_id: String,
    flows: Mutex<(u64, Vec<Flow>)>,
    /// 원본의 `hasUI`: 호스트(TUI가 대신하는 자리)면 참이다. 거짓(print)이면 답 기한(환경 변수)이 걸린다.
    interactive: AtomicBool,
    /// 이 프로세스에 로컬 선택창(TUI)이 있는가(원본 `context.ui`). 있으면 원격이 질문을 닫아도 선택창이 남고 실행은 멈추지 않는다.
    local_ui: AtomicBool,
    /// 원격 답 쪽이 질문을 닫아 실행이 멈췄다는 표지(호스트가 실행 끝을 낼 때 한 번 읽는다).
    remote_cancelled: AtomicBool,
    /// 원격 답 쪽이 질문을 오류로 닫았을 때의 문구(재구현 확장; `fail`).
    remote_error: Mutex<Option<String>>,
    /// 워크플로 게이트 저장소. 있으면 질문이 선택창·`ask.answer` 대신 게이트(Q12·`workflow.gate_answer`)로 간다(브로커가 띄운 헤드리스 호스트).
    gates: std::sync::OnceLock<Arc<gates::Gates>>,
}

impl PendingAsks {
    pub fn new(session_id: &str) -> PendingAsks {
        PendingAsks { session_id: session_id.to_string(), flows: Mutex::new((0, Vec::new())), interactive: AtomicBool::new(false), local_ui: AtomicBool::new(false), remote_cancelled: AtomicBool::new(false), remote_error: Mutex::new(None), gates: std::sync::OnceLock::new() }
    }

    /// 질문을 워크플로 게이트로 낸다(원본 `canUseWorkflowGate`: UI도 답 원천도 없는 헤드리스 호스트). 한 번만 켠다.
    pub fn enable_gates(&self, gates: Arc<gates::Gates>) {
        let _ = self.gates.set(gates);
    }

    /// 켜져 있는 게이트 저장소.
    pub fn gates(&self) -> Option<&Arc<gates::Gates>> {
        self.gates.get()
    }

    /// 호스트가 질문에 답하는 쪽이 있다고 알린다.
    pub fn set_interactive(&self, interactive: bool) {
        self.interactive.store(interactive, Ordering::SeqCst);
    }

    /// 로컬 선택창(TUI)이 질문에 답한다고 알린다(원본 `hasUI && ui`). 켜면 답 기한도 없다(`set_interactive`와 같이 켠다).
    pub fn set_local_ui(&self, local_ui: bool) {
        self.local_ui.store(local_ui, Ordering::SeqCst);
    }

    fn lock(&self) -> MutexGuard<'_, (u64, Vec<Flow>)> {
        self.flows.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 질문을 올리고 첫 요청을 연다. 결과는 마지막 질문에 답이 오면 `done`으로 간다.
    #[cfg(test)]
    fn open(&self, questions: Vec<Question>) -> (u64, oneshot::Receiver<ToolResult>) {
        self.open_with(questions, false, false)
    }

    fn open_with(&self, questions: Vec<Question>, local_only: bool, human_blocked: bool) -> (u64, oneshot::Receiver<ToolResult>) {
        let (tx, rx) = oneshot::channel();
        let mut guard = self.lock();
        guard.0 += 1;
        let key = guard.0;
        let question_ids = questions.iter().map(|_| new_id()).collect();
        let outcomes = questions.iter().map(|_| None).collect();
        guard.1.push(Flow {
            questions,
            question_ids,
            index: 0,
            step: Step::Selector,
            selected: Vec::new(),
            outcomes,
            toggled: None,
            request_id: new_id(),
            done: Some(tx),
            key,
            local_only,
            human_blocked,
            remote_cancel: Arc::new(tokio::sync::Notify::new()),
            local_cancel: Arc::new(tokio::sync::Notify::new()),
        });
        (key, rx)
    }

    fn close(&self, key: u64) {
        self.lock().1.retain(|f| f.key != key);
    }

    /// 원본 `listPendingAsks`: 지금 원격 답을 기다리는 요청들(올라온 차례; `local_only` 인간 차단 질문 제외).
    pub fn list(&self) -> Vec<Value> {
        self.lock().1.iter().filter(|f| !f.local_only).map(|f| f.request(&self.session_id)).collect()
    }

    /// 원격 취소로 실행이 멈췄는가(한 번 읽으면 지운다).
    pub fn take_remote_cancelled(&self) -> bool {
        self.remote_cancelled.swap(false, Ordering::SeqCst)
    }

    /// 질문의 원격 취소·로컬 취소 신호(`open`이 돌려준 열쇠로).
    fn cancel_signals(&self, key: u64) -> Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)> {
        self.lock().1.iter().find(|f| f.key == key).map(|f| (f.remote_cancel.clone(), f.local_cancel.clone()))
    }

    /// 로컬 선택창이 그릴 요청: 대기 중인 맨 앞 질문(원본은 도구 호출마다 선택창이 하나다).
    pub fn local_view(&self) -> Option<LocalView> {
        let guard = self.lock();
        let flow = guard.1.first()?;
        let q = flow.question();
        let count = flow.questions.len();
        let last = q.options.len().saturating_sub(1);
        let cursor = if q.multi {
            let first = flow.selected.first().and_then(|s| q.options.iter().position(|o| o == s));
            flow.toggled.or(first).unwrap_or_else(|| q.recommended.unwrap_or(0).min(last))
        } else if let Some(at) = flow.selected.first().and_then(|s| q.options.iter().position(|o| o == s)) {
            at
        } else if flow.prior().is_some_and(|o| o.custom.is_some()) {
            q.options.len()
        } else {
            q.recommended.unwrap_or(0)
        };
        let shown = q.options.len() + 1 + usize::from(q.numbered);
        Some(LocalView {
            request_id: flow.request_id.clone(),
            flow_key: flow.key,
            question: q.display_text.clone(),
            options: q.labels(),
            other_label: q.other_label(),
            clarification_label: q.clarification_label(),
            multi: q.multi,
            recommended: q.recommended,
            selected: flow.selected_display(),
            input: match flow.step {
                Step::Selector => None,
                Step::Editor => Some(LocalInput::Custom),
                Step::Clarify => Some(LocalInput::Clarification),
            },
            progress: (count > 1).then_some((flow.index + 1, count)),
            cursor: cursor.min(shown - 1),
        })
    }

    /// 로컬 선택창의 이동·취소 조작이 가리키는 흐름(요청 id가 낡았으면 `stale_request`).
    fn local_flow<R>(&self, id: &str, op: impl FnOnce(&mut Flow) -> Result<R, AskError>) -> Result<R, AskError> {
        let mut guard = self.lock();
        let Some(flow) = guard.1.iter_mut().find(|f| f.request_id == id) else {
            return Err(failure("stale_request", "Ask request is no longer pending in this session."));
        };
        op(flow)
    }

    /// 로컬 →(원본 선택창 `onRight`): 질문이 여럿일 때 지금 질문을 마치고 다음으로 간다. 마지막 질문이면 결과가 난다.
    pub fn local_forward(&self, id: &str) -> Result<(), AskError> {
        let mut guard = self.lock();
        let Some(at) = guard.1.iter().position(|f| f.request_id == id) else {
            return Err(failure("stale_request", "Ask request is no longer pending in this session."));
        };
        let flow = &mut guard.1[at];
        if flow.questions.len() < 2 || flow.step != Step::Selector {
            return Err(failure("invalid_input", "Navigation is not available for this request."));
        }
        flow.forward();
        if flow.finished() {
            guard.1.remove(at);
        }
        Ok(())
    }

    /// 로컬 ←(원본 `onLeft`): 앞 질문으로 돌아간다.
    pub fn local_back(&self, id: &str) -> Result<(), AskError> {
        self.local_flow(id, |flow| {
            if flow.index == 0 || flow.step != Step::Selector {
                return Err(failure("invalid_input", "Navigation is not available for this request."));
            }
            flow.back();
            Ok(())
        })
    }

    /// 인라인 입력창에서 Esc(원본 `onInputModeChange("selector")`): 선택지 목록으로 돌아간다. 새 요청 id로 바뀐다.
    pub fn local_leave_editor(&self, id: &str) -> Result<(), AskError> {
        self.local_flow(id, |flow| {
            if flow.step == Step::Selector {
                return Err(failure("invalid_input", "The request is not waiting for custom input."));
            }
            flow.step = Step::Selector;
            flow.request_id = new_id();
            Ok(())
        })
    }

    /// 선택창의 시간 제한이 다 됐다(원본 `askSingleQuestion`의 `timedOut` 처리): 고른 줄을 반영하고, 고른 것이 하나도 없으면 권장(없으면 첫) 선택지를
    /// 저절로 고르며(`autoSelectOnTimeout`이 거짓인 질문은 비운 채), 이 질문을 끝낸다. 시간 초과는 실행을 멈추지 않는다.
    pub fn local_timeout(&self, id: &str, choice: &TimedChoice) -> Result<(), AskError> {
        let mut guard = self.lock();
        let Some(at) = guard.1.iter().position(|f| f.request_id == id) else {
            return Err(failure("stale_request", "Ask request is no longer pending in this session."));
        };
        guard.1[at].time_out(choice);
        if guard.1[at].finished() {
            guard.1.remove(at);
        }
        Ok(())
    }

    /// 로컬 선택창에서 Esc: 도는 실행을 멈추고 도구는 중단 결과로 끝난다(원본 `context.abort()` 뒤 `ToolAbortError`).
    pub fn local_cancel(&self, id: &str) -> Result<(), AskError> {
        self.local_flow(id, |flow| {
            flow.local_cancel.notify_one();
            Ok(())
        })
    }

    /// 원격 답 쪽이 답을 구하다 실패했다(재구현 확장). 원본은 답 원천이 던진 오류가 `ask` 도구의 실행 오류가 되어
    /// 도구 결과(`failureKind: execution`)로 모델에게 가고 실행은 이어진다(ACP `elicitation/create`가 오류로 답한 경우, 실측).
    pub fn fail(&self, id: &str, message: &str) -> Result<Value, AskError> {
        *self.remote_error.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.to_string());
        let result = self.cancel(id);
        if result.is_err() {
            self.remote_error.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        }
        result
    }

    /// 원격 답 쪽이 질문을 답 없이 닫는다(재구현 확장). 원본은 ACP 클라이언트의 허락 요청이 취소로 끝나면 같은 프로세스의 답 원천이
    /// `undefined`를 돌려주고, `ask` 도구가 `context.abort()`로 실행을 멈춘 뒤 `ToolAbortError`로 끝난다(`tools/ask.ts` 1088–1096).
    /// 성공하면 `{id, sessionId}`. `local_only`(인간 차단 질문) 요청은 원격으로 취소할 수 없다.
    pub fn cancel(&self, id: &str) -> Result<Value, AskError> {
        let guard = self.lock();
        let Some(flow) = guard.1.iter().find(|f| f.request_id == id && !f.local_only) else {
            return Err(failure("stale_request", "Ask request is no longer pending in this session."));
        };
        flow.remote_cancel.notify_one();
        Ok(json!({"id": id, "sessionId": self.session_id}))
    }

    fn answer_inner(&self, id: &str, answer: &Value, allow_local_only: bool) -> Result<Value, AskError> {
        let mut guard = self.lock();
        let Some(at) = guard.1.iter().position(|f| f.request_id == id && (allow_local_only || !f.local_only)) else {
            return Err(failure("stale_request", "Ask request is no longer pending in this session."));
        };
        let Some(answer) = answer.as_object() else {
            return Err(failure("invalid_input", "Expected a typed ask interaction."));
        };
        let Some(flow) = guard.1.get_mut(at) else {
            return Err(failure("stale_request", "Ask request is no longer pending in this session."));
        };
        if !flow.answer_valid(answer) {
            return Err(failure("invalid_input", "Answer does not match the pending request's answerSchema."));
        }
        let settlement = flow.apply(answer);
        if flow.finished() {
            guard.1.remove(at);
        }
        Ok(json!({"id": id, "sessionId": self.session_id, "settlement": settlement}))
    }

    /// 원본 `answerPendingAsk`: 원격/SDK 경로. `local_only`(인간 차단 질문) 요청에는 답할 수 없다.
    pub fn answer(&self, id: &str, answer: &Value) -> Result<Value, AskError> {
        self.answer_inner(id, answer, false)
    }

    /// 로컬 대화형 TUI 선택창 전용 응답 경로(`local_only` 인간 차단 질문 포함).
    pub fn local_answer(&self, id: &str, answer: &Value) -> Result<Value, AskError> {
        self.answer_inner(id, answer, true)
    }
}

/// 흐름을 등록부에서 내리는 자리표. 도구가 끝나거나 취소돼 버려질 때 대기 요청이 남지 않게 한다.
struct Registered<'a> {
    asks: &'a PendingAsks,
    key: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.asks.close(self.key);
    }
}

/// 원본 `resolveAskAnswerDeadlineMs`: 비었거나 양의 안전 정수가 아니거나 한도를 넘으면 기한이 없다.
fn answer_deadline() -> Option<Duration> {
    let parsed: f64 = std::env::var(DEADLINE_ENV).ok()?.trim().parse().ok()?;
    (parsed.fract() == 0.0 && parsed > 0.0 && parsed <= MAX_DEADLINE_MS as f64).then(|| Duration::from_millis(parsed as u64))
}

/// 원본 `ask-contract.ts`의 `isReservedCustomInputOptionLabel`.
fn reserved_label(label: &str) -> bool {
    let lowered = nfkc_lower(label);
    let trimmed = lowered.trim();
    let without_numbering = {
        let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
        match trimmed[digits..].strip_prefix(['.', ')']) {
            Some(rest) if digits > 0 && rest.starts_with(char::is_whitespace) => rest.trim_start(),
            _ => trimmed,
        }
    };
    // `/^other[\p{P}\p{S}\s]*$/u`이면서 글자 그대로 "other"는 아닌 것.
    if let Some(rest) = without_numbering.strip_prefix("other")
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_whitespace() || is_punct_or_symbol(c))
    {
        return true;
    }
    let words: String = without_numbering.chars().map(|c| if is_punct_or_symbol(c) { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    const ENGLISH: [&str; 7] = ["other type your own", "other specify", "other please specify", "type your own", "write your own", "enter manually", "custom input"];
    if ENGLISH.contains(&words.as_str()) {
        return true;
    }
    let compact: String = words.split_whitespace().collect();
    ["직접입력", "직접입력으로추가", "기타", "기타입력"].contains(&compact.as_str())
}

/// 원본의 `normalize("NFKC").toLowerCase()`. 호환 분해는 전각 영숫자·구두점을 ASCII로 접는 것만 옮긴다.
fn nfkc_lower(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{3000}' => ' ',
            other => other,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// JS `\p{P}\p{S}`에 해당하는 글자(ASCII 구두점·기호와 흔한 유니코드 구두점·기호 구간).
fn is_punct_or_symbol(c: char) -> bool {
    c.is_ascii_punctuation() || matches!(c, '\u{2010}'..='\u{2027}' | '\u{2030}'..='\u{205e}' | '\u{3001}'..='\u{3003}' | '\u{3008}'..='\u{3020}' | '\u{20a0}'..='\u{20cf}' | '\u{2190}'..='\u{2bff}')
}

/// 게이트를 연 질문이 끝나거나 버려질 때 게이트를 거둔다(이미 수락된 게이트는 그대로 둔다).
struct GateGuard {
    gates: Arc<gates::Gates>,
    id: String,
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        self.gates.revoke(&self.id);
    }
}

/// 원본 `questionToGate`(`deep-interview-gate.ts`): 질문 하나의 게이트 열기 입력.
fn gate_input(q: &Question, index: usize, count: usize) -> Result<gates::GateInput, ToolError> {
    use gjc_coordinator::gate_codec::{build_ask_gate_answer_schema_with, valid_ask_gate_stage_state};
    let labels = q.options.clone();
    let allow_empty = q.multi && count > 1;
    let deep_limited = q.deep.is_some() || deep::is_deep_ask_question(&q.text);
    let schema = build_ask_gate_answer_schema_with(q.multi, allow_empty, &labels, deep_limited.then_some(MAX_USER_RESPONSE_LENGTH as u64));
    let (stage, kind) = q.gate.clone().unwrap_or_else(|| ("deep-interview".into(), "question".into()));
    let options = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let mut option = Map::new();
            option.insert("value".into(), json!({"selected": [label]}));
            option.insert("label".into(), json!(label));
            if q.recommended == Some(i) {
                option.insert("description".into(), json!("recommended"));
            }
            Value::Object(option)
        })
        .collect();
    let mut state = Map::new();
    state.insert("question_id".into(), json!(q.id));
    state.insert("multi".into(), json!(q.multi));
    state.insert("options".into(), json!(labels));
    state.insert("other_option".into(), json!(OTHER_OPTION));
    state.insert("clarification_action".into(), json!("clarify"));
    state.insert("allow_empty".into(), json!(allow_empty));
    state.insert("navigation_label".into(), json!(if index + 1 == count { "Done" } else { "Next" }));
    match &q.deep {
        Some(meta) => {
            state.insert("deep_interview_metadata".into(), json!(true));
            for key in ["round", "component", "dimension", "ambiguity", "round_id", "confused_terms", "references"] {
                if let Some(value) = meta.get(key).filter(|v| !v.is_null()) {
                    state.insert(key.into(), value.clone());
                }
            }
        }
        None => state.extend(deep_question_state(&q.text)),
    }
    let state = Value::Object(state);
    if !valid_ask_gate_stage_state(&state) {
        return Err(ToolError::new("Ask gate stage state is invalid."));
    }
    Ok(gates::GateInput { stage, kind, schema, options, context: json!({"title": q.text, "prompt": q.text, "stage_state": state}) })
}

/// 원본 `deepInterviewQuestionState`: 질문 글의 `Round N | … | Ambiguity: …` 머리에서 뽑는 단계 상태.
fn deep_question_state(text: &str) -> Map<String, Value> {
    use regex::Regex;
    let mut state = Map::new();
    let round = Regex::new(r"(?im)^Round\s+(\d+)\s+\|\s+([^|]+?)\s+\|\s+Ambiguity:\s*(.+?)\s*$").ok();
    if let Some(c) = round.and_then(|re| re.captures(text)) {
        if let Ok(n) = c[1].parse::<u64>()
            && n <= 9_007_199_254_740_991
        {
            state.insert("round".into(), json!(n));
        }
        let mode = c[2].trim();
        if !mode.is_empty() {
            state.insert("mode".into(), json!(mode));
            let normalized = mode.to_lowercase();
            if normalized.contains("topology") {
                state.insert("topology_gate".into(), json!(true));
            }
            if ["contrarian", "simplifier", "ontologist"].iter().any(|k| normalized.contains(k)) {
                state.insert("challenge_mode".into(), json!(normalized));
            }
        }
        let raw = c[3].trim();
        if let Ok(ambiguity) = raw.parse::<f64>()
            && ambiguity.is_finite()
            && (0.0..=1.0).contains(&ambiguity)
        {
            state.insert("ambiguity".into(), json!(ambiguity));
        }
    }
    if Regex::new(r"(?im)Round\s+0\s+\|\s+Topology confirmation").is_ok_and(|re| re.is_match(text)) {
        state.insert("round".into(), json!(0));
        state.insert("mode".into(), json!("Topology confirmation"));
        state.insert("topology_gate".into(), json!(true));
    }
    state
}

/// 원본 `gateAnswerToResult`: 스키마를 통과한 게이트 답을 질문 결과로 푼다.
fn decode_gate_answer(answer: &Value) -> Result<Outcome, ToolError> {
    let bad = || ToolError::new("answer must be an answer ({ selected: string[]; other?: boolean; custom?: string }) or clarification ({ action: \"clarify\"; question: string })");
    let object = answer.as_object().ok_or_else(bad)?;
    if object.get("action") == Some(&json!("clarify")) {
        let question = object.get("question").and_then(Value::as_str).ok_or_else(bad)?;
        return Ok(Outcome { selected: Vec::new(), custom: None, clarification: Some(question.to_string()), timed_out: false });
    }
    let mut selected: Vec<String> = Vec::new();
    for item in object.get("selected").and_then(Value::as_array).ok_or_else(bad)? {
        let label = item.as_str().ok_or_else(bad)?.to_string();
        if !selected.contains(&label) {
            selected.push(label);
        }
    }
    let custom = (object.get("other") == Some(&json!(true))).then(|| object.get("custom").and_then(Value::as_str).unwrap_or("").to_string());
    Ok(Outcome { selected, custom, clarification: None, timed_out: false })
}

/// 도구 인자 검사의 오류 문구(원본 검사기의 `Validation failed for tool …` 형식).
fn validation_error(path: &str, message: &str) -> ToolError {
    ToolError::new(format!("Validation failed for tool \"ask\":\n  - {}: {message}\n\nRejected fields:\n  - /{}", path.replace('/', "."), path))
}

fn parse_questions(args: &Value) -> Result<Vec<Question>, ToolError> {
    let list = args.get("questions").and_then(Value::as_array).ok_or_else(|| validation_error("questions", "Invalid input: expected array, received undefined"))?;
    let mut out = Vec::with_capacity(list.len());
    for (i, q) in list.iter().enumerate() {
        let text = q.get("question").and_then(Value::as_str).unwrap_or("").to_string();
        if !has_non_space(&text) {
            return Err(validation_error(&format!("questions/{i}/question"), "ask question body must contain non-whitespace text"));
        }
        let mut options = Vec::new();
        for (j, o) in q.get("options").and_then(Value::as_array).into_iter().flatten().enumerate() {
            let label = o.get("label").and_then(Value::as_str).unwrap_or("").to_string();
            if reserved_label(&label) {
                return Err(validation_error(
                    &format!("questions/{i}/options/{j}/label"),
                    "ask option labels must not imitate the reserved custom-input control; omit the pseudo-option and let the Ask UI add Other (type your own)",
                ));
            }
            options.push(label);
        }
        let recommended = valid_recommended(q.get("recommended").and_then(Value::as_f64), options.len());
        // 심화 면접 질문(본문이 라운드·위상 형식이거나 `deepInterview` 메타가 있다)은 번호와 되묻기 선택지가 붙는다(원본 `shouldNumberOptions`).
        let meta = q.get("deepInterview").filter(|m| !m.is_null());
        let prompt = deep::format_selector_prompt(&text);
        let numbered = prompt.is_some() || meta.is_some() || deep::is_deep_ask_question(&text);
        // 의도 계약·검토 질문과 질문이 아닌 워크플로 게이트는 시간이 다 돼도 저절로 고르지 않는다(원본 `autoSelectOnTimeout`).
        let intent = meta.is_some_and(|m| m.get("intent_contract").is_some() || m.get("intent_review").is_some());
        let gate_other = q.get("workflowGate").and_then(|g| g.get("kind")).and_then(Value::as_str).is_some_and(|k| k != "question");
        out.push(Question {
            id: q.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            display_text: prompt.unwrap_or_else(|| text.clone()),
            text,
            options,
            multi: q.get("multi").and_then(Value::as_bool).unwrap_or(false),
            recommended,
            numbered,
            no_auto_select: intent || gate_other,
            deep: meta.cloned(),
            gate: q.get("workflowGate").and_then(|g| Some((g.get("stage")?.as_str()?.to_string(), g.get("kind")?.as_str()?.to_string()))),
        });
    }
    Ok(out)
}

/// 위조 불가능한 기본 `AskTool` 인스턴스 등록부(원본 `builtinAskTools = new WeakSet()`).
static BUILTIN_ASK_TOOLS: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
/// `guard_tool_for_ultragoal_ask`가 이미 감싼 래퍼 등록부(원본 `guardedAskTools = new WeakSet()`).
#[allow(dead_code)]
static GUARDED_ASK_TOOLS: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
/// 현재 열려 있는 인간 차단 질문 예약 집합(`"<session_id>:<classification_event_id>"`, 원본 `humanBlockedAsksInFlight`).
static HUMAN_BLOCKED_ASKS_IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// 도구가 기본 내장 `AskTool`인지 확인한다(원본 `isBuiltinAskTool`).
#[allow(dead_code)]
pub fn is_builtin_ask_tool(tool: &Arc<dyn AgentTool>) -> bool {
    let ptr = Arc::as_ptr(tool) as *const () as usize;
    BUILTIN_ASK_TOOLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&ptr)
}

/// 인간 차단 질문의 진행 중 예약 가드. 정산 실패 시 `release = false`로 닫힌 상태를 유지한다.
struct InFlightGuard {
    key: String,
    release: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.release {
            HUMAN_BLOCKED_ASKS_IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.key);
        }
    }
}

/// 원본 `guardToolForUltragoalAsk`: `ask` 이름의 도구를 Ultragoal 질문 가드로 감싼다.
/// 인간 차단 승인은 기본 내장 `AskTool`만 허용하고 커스텀 `ask` 도구는 거절한다.
#[allow(dead_code)]
struct UltragoalGuardedAskTool {
    inner: Arc<dyn AgentTool>,
    store: crate::workflow_state::Store,
    agent_dir: Option<PathBuf>,
}

impl Drop for UltragoalGuardedAskTool {
    fn drop(&mut self) {
        let ptr = self as *const Self as usize;
        GUARDED_ASK_TOOLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&ptr);
    }
}

impl AgentTool for UltragoalGuardedAskTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> Value {
        self.inner.parameters()
    }
    fn raw_argument_validation(&self, args: &Value) -> gjc_core::RawArgumentValidation {
        self.inner.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.inner.display_safe_escaped_arg_fields()
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let receipt = crate::workflow_state::ultragoal::assert_ask_allowed(&self.store, self.agent_dir.as_deref(), &args).map_err(ToolError::new)?;
            if receipt.is_some() && !is_builtin_ask_tool(&self.inner) {
                return Err(ToolError::new(
                    "Ultragoal ask guard: custom ask tools are not permitted for human-blocked admits. Only the built-in AskTool supports durable one-question settlement.",
                ));
            }
            if ctx.cancel.is_cancelled() {
                return Err(ToolError::new("Ask input was cancelled"));
            }
            self.inner.execute(tool_call_id, args, ctx).await
        })
    }
}

/// 원본 `guardToolForUltragoalAsk`: `name == "ask"`인 도구를 한 번만 감싸 돌려준다.
#[allow(dead_code)]
pub fn guard_tool_for_ultragoal_ask(tool: Arc<dyn AgentTool>, store: crate::workflow_state::Store, agent_dir: Option<PathBuf>) -> Arc<dyn AgentTool> {
    if tool.name() != "ask" {
        return tool;
    }
    let ptr = Arc::as_ptr(&tool) as *const () as usize;
    if GUARDED_ASK_TOOLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&ptr) {
        return tool;
    }
    let wrapped = Arc::new(UltragoalGuardedAskTool { inner: tool, store, agent_dir });
    let wrapped_ptr = Arc::as_ptr(&wrapped) as usize;
    GUARDED_ASK_TOOLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(wrapped_ptr);
    wrapped
}

/// `ask` 도구.
pub struct AskTool {
    pending: Arc<PendingAsks>,
    /// 심화 면접 질문 단계(원본 `getDeepInterviewAskStage`). 없으면 늘 일반 스키마다.
    stage: Option<AskStageFn>,
    /// 심화 면접 라운드 기록기(원본 `appendOrMergeDeepInterviewRound`). 없으면 적지 않는다.
    recorder: Option<RecordFn>,
    /// 실행 승인 게이트 및 Ultragoal 질문 가드용 워크플로 상태 저장소. 없으면 적지 않는다.
    approvals: Option<crate::workflow_state::Store>,
    /// 세션 프로필 설정 디렉터리(선택; 없으면 프로세스 기본 경로).
    agent_dir: Option<PathBuf>,
}

impl Drop for AskTool {
    fn drop(&mut self) {
        let ptr = self as *const Self as usize;
        BUILTIN_ASK_TOOLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&ptr);
    }
}

/// 실행 승인 게이트 질문 하나(보이기 전에 붙잡은 게시물과 함께).
struct ApprovalSpec {
    index: usize,
    stage: &'static str,
    id: String,
    presentation: Value,
}

/// 답 하나를 심화 면접 상태에 적는 함수.
pub type RecordFn = Arc<dyn Fn(&crate::workflow_state::di_record::AnswerInput) -> Result<(), String> + Send + Sync>;

/// 답을 적을 질문 하나(도구 인자에서 뽑는다).
struct RoundSpec {
    index: usize,
    meta: Value,
    id: String,
    text: String,
}

/// `deepInterview` 메타가 있고, 워크플로 게이트가 없거나 심화 면접 질문 게이트인 질문들(원본 `#recordDeepInterviewRound`의 앞 검사).
fn round_specs(args: &Value) -> Vec<RoundSpec> {
    let list = args.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    list.iter()
        .enumerate()
        .filter_map(|(index, q)| {
            let meta = q.get("deepInterview").filter(|m| m.is_object())?;
            let gate = q.get("workflowGate").filter(|g| !g.is_null());
            if gate.is_some_and(|g| g.get("stage").and_then(Value::as_str) != Some("deep-interview") || g.get("kind").and_then(Value::as_str) != Some("question")) {
                return None;
            }
            Some(RoundSpec { index, meta: meta.clone(), id: q.get("id").and_then(Value::as_str).unwrap_or("").to_string(), text: q.get("question").and_then(Value::as_str).unwrap_or("").to_string() })
        })
        .collect()
}

/// 지금의 심화 면접 질문 단계를 돌려주는 함수.
pub type AskStageFn = Arc<dyn Fn() -> Option<crate::workflow_state::AskStage> + Send + Sync>;

impl AskTool {
    fn register_builtin(tool: Arc<AskTool>) -> Arc<dyn AgentTool> {
        let ptr = Arc::as_ptr(&tool) as usize;
        BUILTIN_ASK_TOOLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(ptr);
        tool
    }

    #[cfg(test)]
    pub fn shared(pending: Arc<PendingAsks>) -> Arc<dyn AgentTool> {
        Self::register_builtin(Arc::new(AskTool { pending, stage: None, recorder: None, approvals: None, agent_dir: None }))
    }

    #[cfg(test)]
    pub fn shared_with_store(pending: Arc<PendingAsks>, store: crate::workflow_state::Store, agent_dir: Option<PathBuf>) -> Arc<dyn AgentTool> {
        Self::register_builtin(Arc::new(AskTool { pending, stage: None, recorder: None, approvals: Some(store), agent_dir }))
    }

    /// 심화 면접 단계에 따라 스키마가 바뀌는 질문 도구.
    pub fn shared_with_stage(pending: Arc<PendingAsks>, stage: AskStageFn, recorder: Option<RecordFn>, approvals: Option<crate::workflow_state::Store>) -> Arc<dyn AgentTool> {
        Self::register_builtin(Arc::new(AskTool { pending, stage: Some(stage), recorder, approvals, agent_dir: None }))
    }

    /// 실행 승인 게이트 질문의 게시물을 보이기 전에 붙잡는다(원본 `captureExecutionApprovalPresentation`). 못 붙잡으면 질문을 열지 않는다.
    fn capture_approvals(&self, args: &Value) -> Result<Vec<ApprovalSpec>, ToolError> {
        use crate::workflow_state::exec_approval;
        let Some(store) = &self.approvals else { return Ok(Vec::new()) };
        let list = args.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let mut out = Vec::new();
        for (index, q) in list.iter().enumerate() {
            let gate = q.get("workflowGate");
            let Some(stage) = exec_approval::gate_stage(gate.and_then(|g| g.get("stage")).and_then(Value::as_str).unwrap_or(""), gate.and_then(|g| g.get("kind")).and_then(Value::as_str).unwrap_or("")) else { continue };
            let presentation = exec_approval::capture_presentation(store, stage).map_err(|e| ToolError::new(format!("Execution approval publication could not be authenticated: {e}")))?;
            out.push(ApprovalSpec { index, stage, id: q.get("id").and_then(Value::as_str).unwrap_or("").to_string(), presentation });
        }
        Ok(out)
    }

    /// 실행 승인 게이트의 답을 기록한다(원본 `#recordDeepInterviewExecutionApproval`): ultragoal 실행을 하나만 고른 답이면 승인 기록을 남기고,
    /// 다른 답(직접 입력 포함)이면 대기 중인 승인을 거둔다. 게이트 id는 헤드리스면 연 게이트의 id, 아니면 `interactive-<uuid>`다.
    fn record_approvals(&self, specs: &[ApprovalSpec], result: &ToolResult, tool_call_id: &str, gate_ids: &[Option<String>]) -> Result<(), ToolError> {
        use crate::workflow_state::exec_approval;
        let Some(store) = &self.approvals else { return Ok(()) };
        if specs.is_empty() || result.is_error {
            return Ok(());
        }
        let Some(details) = &result.details else { return Ok(()) };
        for spec in specs {
            let detail = match details.get("results").and_then(Value::as_array) {
                Some(list) => list.get(spec.index),
                None => Some(details),
            };
            let selected: Vec<String> = detail.and_then(|d| d.get("selectedOptions")).and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            let custom = detail.and_then(|d| d.get("customInput")).is_some_and(Value::is_string);
            if !exec_approval::is_execution_target(&selected) || custom {
                exec_approval::revoke(store, spec.stage).map_err(ToolError::new)?;
                continue;
            }
            let gate_id = gate_ids.get(spec.index).cloned().flatten().unwrap_or_else(|| format!("interactive-{}", uuid::Uuid::new_v4()));
            let answer = exec_approval::ApprovalAnswer { stage: spec.stage, question_id: &spec.id, gate_id: &gate_id, tool_call_id, selected: &selected, presentation: &spec.presentation };
            exec_approval::record(store, &answer).map_err(ToolError::new)?;
        }
        Ok(())
    }

    /// 끝난 질문들의 답을 심화 면접 라운드로 적는다(원본은 질문마다 답이 정해질 때 적는다).
    /// 되묻기를 고른 답과 빈 답(취소, 의도 질문·인간 차단 질문의 시간 만료)은 적지 않는다.
    fn record_rounds(&self, specs: &[RoundSpec], result: &ToolResult, human_blocked: bool) -> Result<(), ToolError> {
        let Some(recorder) = &self.recorder else { return Ok(()) };
        if specs.is_empty() || result.is_error || self.stage.as_ref().and_then(|f| f()).is_none() {
            return Ok(());
        }
        let Some(details) = &result.details else { return Ok(()) };
        for spec in specs {
            let detail = match details.get("results").and_then(Value::as_array) {
                Some(list) => list.get(spec.index),
                None => Some(details),
            };
            let Some(detail) = detail else { continue };
            if detail.get("clarificationQuestion").is_some() {
                continue;
            }
            let timed_out = detail.get("timedOut") == Some(&Value::Bool(true));
            if timed_out && human_blocked {
                continue;
            }
            let selected: Vec<String> = detail.get("selectedOptions").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            let custom = detail.get("customInput").and_then(Value::as_str).map(str::to_string);
            if selected.is_empty() && custom.is_none() {
                continue;
            }
            let input = crate::workflow_state::di_record::AnswerInput::from_meta(&spec.meta, &spec.id, &spec.text, selected, custom);
            if timed_out && input.required() {
                continue;
            }
            if let Err(e) = recorder(&input)
                && input.required()
            {
                return Err(ToolError::new(e));
            }
        }
        Ok(())
    }

    /// 헤드리스 호스트의 질문 길(원본 `tools/ask.ts` 1445–1500의 `canUseWorkflowGate` 갈래): 질문마다 게이트를 열고(`emitGate`) `workflow.gate_answer`가
    /// 올 때까지 기다린다. 답은 `gateAnswerToResult`로 풀어 결과에 담고, 취소·기한 만료·도구 종료 때는 게이트를 거둔다(`revokeGate`).
    async fn run_gated(&self, gates: &Arc<gates::Gates>, questions: &[Question], ctx: &ToolContext, gate_ids: &mut Vec<Option<String>>) -> Result<ToolResult, ToolError> {
        let count = questions.len();
        let mut results: Vec<Option<Outcome>> = questions.iter().map(|_| None).collect();
        for (index, q) in questions.iter().enumerate() {
            let input = gate_input(q, index, count)?;
            let (gate_id, answered) = gates.emit(input).map_err(ToolError::new)?;
            if gate_ids.len() <= index {
                gate_ids.resize(index + 1, None);
            }
            if let Some(slot) = gate_ids.get_mut(index) {
                *slot = Some(gate_id.to_string());
            }
            let _guard = GateGuard { gates: gates.clone(), id: gate_id };
            // 헤드리스 질문만 기한이 걸린다(원본 `askAnswerDeadlineMs`): 기한이 지나면 실행을 끊고 중단 결과를 낸다.
            let deadline = if self.pending.interactive.load(Ordering::SeqCst) { None } else { answer_deadline() };
            let expired = async {
                match deadline {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(expired);
            let answer = tokio::select! {
                result = answered => result.map_err(|_| ToolError::new("Ask input was cancelled"))?,
                _ = ctx.cancel.cancelled() => return Err(ToolError::new("Ask input was cancelled")),
                () = &mut expired => {
                    if let Some(scope) = &ctx.scope {
                        scope.abort_run();
                    }
                    return Ok(ToolResult::error(ABORTED).with_details(json!({})));
                }
            };
            if let Some(slot) = results.get_mut(index) {
                *slot = Some(decode_gate_answer(&answer)?);
            }
        }
        Ok(render_result(questions, &results, false))
    }

    /// `(결과, 취소 여부)`: 취소 여부는 인간 차단 질문 예약 해제 판정에 쓴다.
    async fn run(&self, questions: Vec<Question>, ctx: &ToolContext, gate_ids: &mut Vec<Option<String>>, human_blocked: bool) -> (Result<ToolResult, ToolError>, bool) {
        if human_blocked && !self.pending.local_ui.load(Ordering::SeqCst) {
            if let Some(scope) = &ctx.scope {
                scope.abort_run();
            }
            return (
                Err(ToolError::new(
                    "Ultragoal ask guard: a human-blocked ask requires interactive UI. This should have been caught by the guard earlier.",
                )),
                false,
            );
        }
        if !human_blocked
            && let Some(gates) = self.pending.gates.get()
        {
            let res = self.run_gated(gates, &questions, ctx, gate_ids).await;
            let cancelled = ctx.cancel.is_cancelled() || res.as_ref().is_ok_and(|r| r.is_error);
            return (res, cancelled);
        }
        let (key, answered) = self.pending.open_with(questions, human_blocked, human_blocked);
        let _registered = Registered { asks: &self.pending, key };
        let signals = self.pending.cancel_signals(key);
        // 헤드리스 질문만 기한이 걸린다(원본 `askAnswerDeadlineMs`): 기한이 지나면 실행을 끊고 중단 결과를 낸다.
        let deadline = if self.pending.interactive.load(Ordering::SeqCst) || human_blocked { None } else { answer_deadline() };
        let local_ui = self.pending.local_ui.load(Ordering::SeqCst);
        let expired = async {
            match deadline {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        let local_closed = async {
            match &signals {
                Some((_, signal)) => signal.notified().await,
                None => std::future::pending().await,
            }
        };
        let mut answered = answered;
        tokio::pin!(expired, local_closed);
        // 원격이 질문을 닫는 신호는 로컬 선택창이 있으면 무시한다(원본: 선택창이 있으면 원격의 `undefined` 답·오류는 영원히 풀리지 않는 약속이 된다).
        // 그동안에도 선택창의 답이 이기고, 낡은 오류 문구는 남기지 않는다.
        loop {
            let remote_signal = async {
                match &signals {
                    Some((signal, _)) => signal.notified().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                result = &mut answered => match result {
                    Ok(res) => return (Ok(res), false),
                    Err(_) => return (Err(ToolError::new("Ask input was cancelled")), true),
                },
                () = remote_signal => {
                    let message = self.pending.remote_error.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    if local_ui || human_blocked {
                        continue;
                    }
                    if let Some(message) = message {
                        return (Err(ToolError::new(message)), false);
                    }
                    self.pending.remote_cancelled.store(true, Ordering::SeqCst);
                    // 원격이 질문을 닫으면 도는 실행도 멈추고 도구는 중단 결과로 끝난다(헤드리스에서만: 원본은 `!extensionUi`).
                    if let Some(scope) = &ctx.scope {
                        scope.abort_run();
                    }
                    return (Ok(ToolResult::error(ABORTED).with_details(json!({}))), true);
                }
                () = &mut local_closed => {
                    // 로컬 선택창의 Esc: 도는 실행을 멈추고(원본 `context.abort()`) 중단 결과로 끝난다.
                    if let Some(scope) = &ctx.scope {
                        scope.abort_run();
                    }
                    return (Ok(ToolResult::error(ABORTED).with_details(json!({}))), true);
                }
                _ = ctx.cancel.cancelled() => return (Err(ToolError::new("Ask input was cancelled")), true),
                () = &mut expired => {
                    if let Some(scope) = &ctx.scope {
                        scope.abort_run();
                    }
                    return (Ok(ToolResult::error(ABORTED).with_details(json!({}))), true);
                }
            }
        }
    }
}

impl AgentTool for AskTool {
    fn name(&self) -> &str {
        "ask"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        use crate::workflow_state::AskStage;
        let raw = match self.stage.as_ref().and_then(|f| f()) {
            Some(AskStage::Topology) => PARAMETERS_TOPOLOGY,
            Some(AskStage::PostTopology) => PARAMETERS_POST_TOPOLOGY,
            None => PARAMETERS,
        };
        serde_json::from_str(raw).unwrap_or(Value::Null)
    }
    /// 원본 `rawArgumentValidation`: 지금의 심화 면접 질문 단계로 원시 인자 계약을 따진다.
    fn raw_argument_validation(&self, args: &Value) -> gjc_core::RawArgumentValidation {
        contract::recover_round_zero_intent_contract(args, self.stage.as_ref().and_then(|f| f()))
    }
    /// 원본 `displaySafeEscapedArgFields`: 질문 글과 선택지 라벨은 화면에만 보인다.
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        &["questions.question", "questions.options.label"]
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            use crate::workflow_state::ultragoal;
            let receipt = match &self.approvals {
                Some(store) => ultragoal::assert_ask_allowed(store, self.agent_dir.as_deref(), &args).map_err(ToolError::new)?,
                None => None,
            };
            let Some(receipt) = receipt else {
                let questions = parse_questions(&args)?;
                let specs = round_specs(&args);
                let approvals = self.capture_approvals(&args)?;
                let mut gate_ids = Vec::new();
                let (result, _) = self.run(questions, &ctx, &mut gate_ids, false).await;
                let result = result?;
                self.record_rounds(&specs, &result, false)?;
                self.record_approvals(&approvals, &result, tool_call_id, &gate_ids)?;
                return Ok(result);
            };
            let Some(store) = &self.approvals else {
                return Err(ToolError::new("Ultragoal ask guard: missing workflow state store."));
            };
            // 검증된 인간 차단 질문은 대화형 UI 세션에서만 허용한다(원격/헤드리스 응답 경로 차단).
            if !self.pending.local_ui.load(Ordering::SeqCst) {
                return Err(ToolError::new(
                    "Ultragoal ask guard: a human-only blocker admits an ask only in an interactive session. Record the blocker with `gjc ultragoal record-review-blockers` instead.",
                ));
            }
            let questions = parse_questions(&args)?;
            let specs = round_specs(&args);
            let approvals = self.capture_approvals(&args)?;
            let reservation = format!("{}:{}", receipt.session_id, receipt.classification_event_id);
            {
                let mut in_flight = HUMAN_BLOCKED_ASKS_IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !in_flight.insert(reservation.clone()) {
                    return Err(ToolError::new(
                        "Ultragoal ask guard: the single ask for this human-only blocker is already open or was already answered.",
                    ));
                }
            }
            let mut in_flight_guard = InFlightGuard { key: reservation, release: true };
            let reserved = ultragoal::record_human_blocked_ask_reserved(store, &receipt.classification_event_id, || {
                ultragoal::is_human_blocked_ask_receipt_current(store, &receipt.classification_event_id)
            })
            .map_err(|e| {
                ToolError::new(format!(
                    "Ultragoal ask guard: the single ask for this human-only blocker could not be reserved, so it was not opened: {e}"
                ))
            })?;
            if !reserved {
                return Err(ToolError::new(
                    "Ultragoal ask guard: the single ask for this human-only blocker is already open or was already answered.",
                ));
            }
            let mut gate_ids = Vec::new();
            let (run_res, cancelled) = self.run(questions, &ctx, &mut gate_ids, true).await;
            if cancelled {
                if let Err(err) = ultragoal::record_human_blocked_ask_released(store, &receipt.classification_event_id) {
                    in_flight_guard.release = false;
                    eprintln!("ask: releasing the cancelled human-blocked ask failed: {err}");
                }
                return run_res;
            }
            let result = run_res?;
            self.record_rounds(&specs, &result, true)?;
            self.record_approvals(&approvals, &result, tool_call_id, &gate_ids)?;
            let user_answered = result
                .details
                .as_ref()
                .is_none_or(|d| d.get("timedOut") != Some(&Value::Bool(true)) && d.get("clarificationQuestion").is_none());
            if !user_answered {
                if let Err(err) = ultragoal::record_human_blocked_ask_released(store, &receipt.classification_event_id) {
                    in_flight_guard.release = false;
                    eprintln!("ask: releasing the unanswered human-blocked ask failed: {err}");
                }
                return Ok(result);
            }
            if let Err(err) = ultragoal::record_human_blocked_ask_answered(store, &receipt.classification_event_id) {
                in_flight_guard.release = false;
                eprintln!("ask: recording the human-blocked ask answer failed: {err}");
            }
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: &str, labels: &[&str], multi: bool) -> Question {
        Question { id: id.into(), text: format!("{id}?"), display_text: format!("{id}?"), options: labels.iter().map(|s| (*s).into()).collect(), multi, recommended: None, numbered: false, no_auto_select: false, deep: None, gate: None }
    }

    fn value(v: &str) -> Value {
        json!({"kind": "value", "value": v})
    }

    fn forward() -> Value {
        json!({"kind": "control", "controlId": "navigation_forward"})
    }

    fn only_request(asks: &PendingAsks) -> Value {
        let list = asks.list();
        assert_eq!(list.len(), 1, "{list:?}");
        list[0].clone()
    }

    fn request_id(asks: &PendingAsks) -> String {
        only_request(asks)["id"].as_str().unwrap().to_string()
    }

    #[test]
    fn 단일_질문의_요청은_원본_키_차례와_선택지를_갖는다() {
        let asks = PendingAsks::new("s1");
        let mut q = question("q1", &["빠르게", "안전하게"], false);
        q.recommended = Some(1);
        let (_, _rx) = asks.open(vec![q]);
        let request = only_request(&asks);
        let keys: Vec<&str> = request.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["question", "options", "interaction", "recommendedIndex", "transitionCount", "multi", "selectedOptions", "controls", "questionId", "id", "sessionId", "answerSchema"]);
        assert_eq!(request["options"], json!(["빠르게", "안전하게", OTHER_OPTION]));
        assert_eq!(request["recommendedIndex"], 1);
        assert_eq!(request["controls"], json!([]));
        assert_eq!(request["sessionId"], "s1");
        assert_eq!(
            request["answerSchema"],
            json!({"oneOf": [{"type": "object", "additionalProperties": false, "required": ["kind", "value"], "properties": {"kind": {"const": "value"}, "value": {"type": "string", "enum": ["빠르게", "안전하게", OTHER_OPTION]}}}]})
        );
    }

    #[test]
    fn 선택지를_고르면_commit으로_정산하고_결과를_내며_요청이_내려간다() {
        let asks = PendingAsks::new("s1");
        let (_, mut rx) = asks.open(vec![question("q1", &["가", "나"], false)]);
        let id = request_id(&asks);
        let answered = asks.answer(&id, &value("나")).unwrap();
        assert_eq!(answered, json!({"id": id, "sessionId": "s1", "settlement": {"kind": "commit"}}));
        let result = rx.try_recv().unwrap();
        assert_eq!(result.joined_text(), "User selected: 나");
        assert_eq!(result.details.unwrap(), json!({"question": "q1?", "options": ["가", "나"], "multi": false, "selectedOptions": ["나"]}));
        assert!(asks.list().is_empty());
        assert_eq!(asks.answer(&id, &value("나")).unwrap_err().code, "stale_request", "이미 답한 요청");
    }

    #[test]
    fn 답의_검사는_없는_id_다음_객체_여부_다음_스키마_차례다() {
        let asks = PendingAsks::new("s1");
        let (_, _rx) = asks.open(vec![question("q1", &["가"], false)]);
        let id = request_id(&asks);
        assert_eq!(asks.answer("없음", &json!(null)).unwrap_err(), failure("stale_request", "Ask request is no longer pending in this session."));
        for bad in [json!("가"), json!(["가"]), json!(null), json!(0)] {
            assert_eq!(asks.answer(&id, &bad).unwrap_err(), failure("invalid_input", "Expected a typed ask interaction."), "{bad}");
        }
        let schema = failure("invalid_input", "Answer does not match the pending request's answerSchema.");
        for bad in [json!({}), json!({"kind": "value"}), value("없는 선택"), json!({"kind": "value", "value": "가", "extra": 1}), forward(), json!({"kind": "value", "value": 7}), json!({"kind": "other", "value": "가"})] {
            assert_eq!(asks.answer(&id, &bad).unwrap_err(), schema, "{bad}");
        }
        assert_eq!(asks.list().len(), 1, "잘못된 답은 요청을 건드리지 않는다");
    }

    #[test]
    fn 기타를_고르면_입력창으로_바뀌고_글을_받아_사용자_입력으로_끝난다() {
        let asks = PendingAsks::new("s1");
        let (_, mut rx) = asks.open(vec![question("q1", &["가"], false)]);
        let first = request_id(&asks);
        let moved = asks.answer(&first, &value(OTHER_OPTION)).unwrap();
        assert_eq!(moved["settlement"], json!({"kind": "resolve_without_commit", "reason": "other_transition"}));
        let editor = only_request(&asks);
        assert_ne!(editor["id"], json!(first), "요청이 바뀔 때마다 새 id");
        assert_eq!(editor["interaction"], "custom_editor");
        assert_eq!(editor["options"], json!([]));
        assert_eq!(editor["editor"], json!({"title": "Enter your response:", "prefill": ""}));
        assert_eq!(editor["answerSchema"]["oneOf"][0]["properties"]["value"], json!({"type": "string", "pattern": "\\S"}));
        let id = editor["id"].as_str().unwrap();
        assert_eq!(asks.answer(id, &value("   ")).unwrap_err().code, "invalid_input");
        assert_eq!(asks.answer(id, &forward()).unwrap_err().code, "invalid_input");
        assert_eq!(asks.answer(id, &value("직접 쓴 답\n둘째 줄")).unwrap()["settlement"], json!({"kind": "commit"}));
        let result = rx.try_recv().unwrap();
        assert_eq!(result.joined_text(), "User provided custom input:\n  직접 쓴 답\n  둘째 줄");
        assert_eq!(result.details.unwrap()["selectedOptions"], json!([]));
    }

    #[test]
    fn 복수_선택은_토글마다_새_요청이_되고_고른_것이_있어야_끝낼_수_있다() {
        let asks = PendingAsks::new("s1");
        let (_, mut rx) = asks.open(vec![question("m1", &["X", "Y", "Z"], true)]);
        let first = only_request(&asks);
        assert_eq!(first["controls"], json!([{"id": "navigation_forward", "kind": "navigation", "label": "Done", "enabled": false}]));
        assert_eq!(first["answerSchema"]["oneOf"].as_array().unwrap().len(), 1, "꺼진 제어는 스키마에 없다");
        assert_eq!(asks.answer(first["id"].as_str().unwrap(), &forward()).unwrap_err().code, "invalid_input");
        for (pick, expected) in [("X", json!(["X"])), ("Y", json!(["X", "Y"])), ("X", json!(["Y"]))] {
            let id = request_id(&asks);
            assert_eq!(asks.answer(&id, &value(pick)).unwrap()["settlement"], json!({"kind": "resolve_without_commit", "reason": "toggle"}));
            let next = only_request(&asks);
            assert_ne!(next["id"], json!(id));
            assert_eq!(next["selectedOptions"], expected);
            assert_eq!(next["controls"][0]["enabled"], true);
            assert_eq!(next["answerSchema"]["oneOf"][1]["properties"]["controlId"], json!({"enum": ["navigation_forward"]}));
        }
        let id = request_id(&asks);
        assert_eq!(asks.answer(&id, &forward()).unwrap()["settlement"], json!({"kind": "commit"}));
        assert_eq!(rx.try_recv().unwrap().joined_text(), "User selected: Y");
    }

    #[test]
    fn 질문이_여럿이면_차례로_올라오고_비운_채_넘기면_취소로_적힌다() {
        let asks = PendingAsks::new("s1");
        let mut second = question("q2", &["X", "Y"], true);
        second.recommended = Some(0);
        let (_, mut rx) = asks.open(vec![question("q1", &["가", "나"], false), second]);
        let q1 = only_request(&asks);
        assert_eq!(q1["question"], "q1?");
        asks.answer(q1["id"].as_str().unwrap(), &value("나")).unwrap();
        let q2 = only_request(&asks);
        assert_eq!(q2["question"], "q2?");
        assert_ne!(q2["questionId"], q1["questionId"], "질문마다 논리 id가 다르다");
        assert_eq!(q2["recommendedIndex"], 0);
        // 질문이 여럿이면 마지막 질문도 아무것도 안 골라 두고 마칠 수 있다.
        assert_eq!(q2["controls"], json!([{"id": "navigation_forward", "kind": "navigation", "label": "Done", "enabled": true}]));
        let settled = asks.answer(q2["id"].as_str().unwrap(), &forward()).unwrap();
        assert_eq!(settled["settlement"], json!({"kind": "resolve_without_commit", "reason": "empty_navigation"}));
        let result = rx.try_recv().unwrap();
        assert_eq!(result.joined_text(), "User answers:\nq1: 나\nq2: (cancelled)");
        assert_eq!(result.details.unwrap()["results"][1], json!({"id": "q2", "question": "q2?", "options": ["X", "Y"], "multi": true, "selectedOptions": []}));
        assert!(asks.list().is_empty());
    }

    #[test]
    fn 여러_질문의_앞쪽_복수_선택은_다음이라_부르고_고른_것과_기타_글을_함께_적는다() {
        let asks = PendingAsks::new("s1");
        let (_, mut rx) = asks.open(vec![question("a", &["X", "Y"], true), question("b", &["P"], false)]);
        let first = only_request(&asks);
        assert_eq!(first["controls"][0]["label"], "Next");
        asks.answer(first["id"].as_str().unwrap(), &value("Y")).unwrap();
        asks.answer(&request_id(&asks), &value(OTHER_OPTION)).unwrap();
        assert_eq!(only_request(&asks)["selectedOptions"], json!(["Y"]), "입력창에도 고른 것이 남는다");
        asks.answer(&request_id(&asks), &value("메모")).unwrap();
        asks.answer(&request_id(&asks), &value("P")).unwrap();
        assert_eq!(rx.try_recv().unwrap().joined_text(), "User answers:\na: \"메모\"\nb: P");
    }

    #[test]
    fn 요청을_내리면_대기_목록에서_사라지고_이후_답은_stale이다() {
        let asks = PendingAsks::new("s1");
        let (key, _rx) = asks.open(vec![question("q1", &["가"], false)]);
        let id = request_id(&asks);
        asks.close(key);
        assert!(asks.list().is_empty());
        assert_eq!(asks.answer(&id, &value("가")).unwrap_err().code, "stale_request");
    }

    #[test]
    fn 권장_번호는_선택지가_둘_이상이고_범위의_정수일_때만_올라온다() {
        assert_eq!(valid_recommended(Some(1.0), 3), Some(1));
        assert_eq!(valid_recommended(Some(3.0), 3), None);
        assert_eq!(valid_recommended(Some(0.5), 3), None);
        assert_eq!(valid_recommended(Some(-1.0), 3), None);
        assert_eq!(valid_recommended(Some(0.0), 1), None, "선택지가 하나면 권장이 없다");
        assert_eq!(valid_recommended(None, 3), None);
    }

    #[test]
    fn 기타_입력칸을_흉내_내는_라벨은_거절하고_진짜_값은_받는다() {
        for label in ["Other (type your own)", "Other (specify)", "other, please specify", "Type your own", "Custom input", "직접 입력", "기타", "3. Other...", "Other:"] {
            assert!(reserved_label(label), "{label}");
        }
        for label in ["Other", "JWT", "기타 사항 없음", "Session cookies"] {
            assert!(!reserved_label(label), "{label}");
        }
    }

    #[test]
    fn 인자_검사는_공백뿐인_질문과_흉내_라벨을_원본_문구로_거절한다() {
        let blank = json!({"questions": [{"id": "a", "question": "  ", "options": []}]});
        assert_eq!(
            parse_questions(&blank).err().unwrap().0,
            "Validation failed for tool \"ask\":\n  - questions.0.question: ask question body must contain non-whitespace text\n\nRejected fields:\n  - /questions/0/question"
        );
        let fake = json!({"questions": [{"id": "a", "question": "q", "options": [{"label": "ok"}, {"label": "기타"}]}]});
        let err = parse_questions(&fake).err().unwrap().0;
        assert!(err.contains("questions.0.options.1.label: ask option labels must not imitate"), "{err}");
        assert!(err.ends_with("Rejected fields:\n  - /questions/0/options/1/label"), "{err}");
    }

    #[test]
    fn 답_기한은_양의_안전_정수만_받고_나머지는_끈다() {
        // 환경 변수는 프로세스 전체가 같이 쓰므로 이 시험 하나에서 차례로 본다.
        for (raw, expected) in [("2000", Some(2000)), (" 5 ", Some(5)), ("0", None), ("-3", None), ("1.5", None), ("abc", None), ("", None), ("2147483648", None), ("2147483647", Some(2_147_483_647))] {
            // SAFETY: 이 파일의 다른 시험은 이 변수를 읽거나 쓰지 않는다.
            unsafe { std::env::set_var(DEADLINE_ENV, raw) };
            assert_eq!(answer_deadline().map(|d| d.as_millis() as u64), expected, "{raw:?}");
        }
        unsafe { std::env::remove_var(DEADLINE_ENV) };
        assert_eq!(answer_deadline(), None);
    }

    #[test]
    fn 도구_정의는_원본_요청에서_뽑은_설명과_스키마다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let tool = AskTool::shared(asks);
        assert_eq!(tool.name(), "ask");
        assert!(tool.description().starts_with("Asks user when you need clarification or input during task execution."));
        assert_eq!(tool.parameters()["properties"]["questions"]["minItems"], 1);
        assert_eq!(tool.parameters()["properties"].as_object().unwrap().keys().next().unwrap(), "_i");
    }

    #[tokio::test]
    async fn 도구는_답이_오면_결과를_내고_취소되면_요청을_내린다() {
        let asks = Arc::new(PendingAsks::new("s"));
        asks.set_interactive(true);
        let tool = AskTool::shared(asks.clone());
        let args = json!({"questions": [{"id": "q1", "question": "고르세요", "options": [{"label": "가"}, {"label": "나"}]}]});
        let ctx = ToolContext::new(".");
        let running = tokio::spawn({
            let tool = tool.clone();
            let args = args.clone();
            let ctx = ctx.clone();
            async move { tool.execute("c1", args, ctx).await }
        });
        let id = loop {
            if let Some(first) = asks.list().first() {
                break first["id"].as_str().unwrap().to_string();
            }
            tokio::task::yield_now().await;
        };
        asks.answer(&id, &value("가")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 가");

        let cancelled = ToolContext::new(".");
        let cancel = cancelled.cancel.clone();
        let running = tokio::spawn({
            let tool = tool.clone();
            async move { tool.execute("c2", args, cancelled).await }
        });
        while asks.list().is_empty() {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        assert_eq!(running.await.unwrap().unwrap_err().0, "Ask input was cancelled");
        assert!(asks.list().is_empty(), "취소되면 대기 요청이 남지 않는다");
    }

    #[tokio::test]
    async fn 원격이_질문을_닫으면_실행을_멈추고_중단_결과로_끝난다() {
        let asks = Arc::new(PendingAsks::new("s"));
        asks.set_interactive(true);
        let tool = AskTool::shared(asks.clone());
        let args = json!({"questions": [{"id": "q1", "question": "고르세요", "options": [{"label": "가"}, {"label": "나"}]}]});
        let scope = Arc::new(gjc_core::SessionScope::new("s"));
        let mut ctx = ToolContext::new(".");
        ctx.scope = Some(scope.clone());
        let running = tokio::spawn(async move { tool.execute("c1", args, ctx).await });
        let id = loop {
            if let Some(first) = asks.list().first() {
                break first["id"].as_str().unwrap().to_string();
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(asks.cancel("낡은-id").unwrap_err().code, "stale_request", "없는 요청은 stale_request입니다");
        assert_eq!(asks.cancel(&id).unwrap(), json!({"id": id, "sessionId": "s"}));
        let result = running.await.unwrap().unwrap();
        assert_eq!(result.joined_text(), "Tool execution was aborted.");
        assert!(result.is_error, "중단 결과는 오류 결과여야 합니다");
        assert!(scope.take_tool_abort(), "도는 실행도 멈춰 달라고 청해야 합니다");
        assert!(asks.list().is_empty(), "닫힌 질문은 대기 요청에서 내려야 합니다");
    }

    /// 로컬 선택창이 있는 도구 실행(스코프 포함)을 띄우고 첫 요청이 올라올 때까지 기다린다.
    async fn spawn_local(asks: &Arc<PendingAsks>, questions: Value) -> (tokio::task::JoinHandle<Result<ToolResult, ToolError>>, Arc<gjc_core::SessionScope>) {
        asks.set_interactive(true);
        asks.set_local_ui(true);
        let tool = AskTool::shared(asks.clone());
        let scope = Arc::new(gjc_core::SessionScope::new("s"));
        let mut ctx = ToolContext::new(".");
        ctx.scope = Some(scope.clone());
        let args = json!({ "questions": questions });
        let running = tokio::spawn(async move { tool.execute("c1", args, ctx).await });
        while asks.local_view().is_none() {
            tokio::task::yield_now().await;
        }
        (running, scope)
    }

    #[tokio::test]
    async fn 로컬_선택은_도구_결과가_되고_선택창_요청이_내려간다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, scope) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "recommended": 1, "options": [{"label": "가"}, {"label": "나"}]}])).await;
        let view = asks.local_view().unwrap();
        assert_eq!((view.cursor, view.multi, view.input.is_some(), view.progress), (1, false, false, None), "커서는 권장 항목에서 시작한다");
        asks.answer(&view.request_id, &value("나")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 나");
        assert!(asks.local_view().is_none(), "답한 요청은 선택창에서 사라진다");
        assert!(!scope.take_tool_abort());
    }

    #[tokio::test]
    async fn 로컬_복수_선택은_토글하고_끝내기로_결과를_낸다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "multi": true, "options": [{"label": "가"}, {"label": "나"}, {"label": "다"}]}])).await;
        let view = asks.local_view().unwrap();
        asks.answer(&view.request_id, &value("가")).unwrap();
        let view = asks.local_view().unwrap();
        assert_eq!(view.selected, vec!["가".to_string()]);
        asks.answer(&view.request_id, &value("다")).unwrap();
        let view = asks.local_view().unwrap();
        assert_eq!(view.selected, vec!["가".to_string(), "다".to_string()]);
        asks.answer(&view.request_id, &forward()).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 가, 다");
    }

    #[tokio::test]
    async fn 로컬_기타는_인라인_입력으로_바뀌고_글을_받아_끝나며_esc는_목록으로_돌아간다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}]}])).await;
        let first = asks.local_view().unwrap();
        asks.answer(&first.request_id, &value(OTHER_OPTION)).unwrap();
        let editor = asks.local_view().unwrap();
        assert!(editor.input == Some(LocalInput::Custom), "기타를 고르면 인라인 입력창이다");
        assert_ne!(editor.request_id, first.request_id);
        asks.local_leave_editor(&editor.request_id).unwrap();
        let back = asks.local_view().unwrap();
        assert!(back.input.is_none(), "Esc는 목록으로 돌아간다");
        asks.answer(&back.request_id, &value(OTHER_OPTION)).unwrap();
        let editor = asks.local_view().unwrap();
        asks.answer(&editor.request_id, &value("직접 쓴 답")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User provided custom input: 직접 쓴 답");
    }

    const ROUND: &str = "Round 2 | Targeting: auth | Why now: gap | Ambiguity: 35%\nWhich login?";

    #[tokio::test]
    async fn 심화_면접_질문은_번호와_되묻기_선택지가_붙고_고른_결과는_원래_글로_돌아온다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": ROUND, "options": [{"label": "가"}, {"label": "나"}]}])).await;
        let view = asks.local_view().unwrap();
        assert_eq!(view.question, "Deep Interview · Round 2 · Ambiguity 35%\nTarget: auth\nWhy now: gap\nWhich login?");
        assert_eq!(view.options, ["1. 가", "2. 나"]);
        assert_eq!((view.other_label.as_str(), view.clarification_label.as_deref()), ("3. Other (type your own)", Some("4. Ask about these choices")));
        let request = asks.list().remove(0);
        assert_eq!(request["transitionCount"], 2);
        assert_eq!(request["options"], json!(["1. 가", "2. 나", "3. Other (type your own)", "4. Ask about these choices"]));
        asks.answer(&view.request_id, &value("2. 나")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 나");
    }

    #[tokio::test]
    async fn 되묻기를_고르면_입력_뒤_선택_없이_질문이_끝난다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": ROUND, "options": [{"label": "가"}]}])).await;
        let view = asks.local_view().unwrap();
        let outcome = asks.answer(&view.request_id, &value("3. Ask about these choices")).unwrap();
        assert_eq!(outcome["settlement"]["reason"], "clarification_transition");
        let editor = asks.local_view().unwrap();
        assert_eq!(editor.input, Some(LocalInput::Clarification));
        assert_eq!(asks.list()[0]["interaction"], "clarification_editor");
        assert_eq!(asks.list()[0]["editor"]["title"], "Ask a clarification question:");
        assert!(asks.answer(&editor.request_id, &value("  ")).is_err(), "빈 되묻기는 거부된다");
        let outcome = asks.answer(&editor.request_id, &value("가가 뭐죠?")).unwrap();
        assert_eq!(outcome["settlement"]["reason"], "clarification_submitted");
        let result = running.await.unwrap().unwrap();
        assert_eq!(result.joined_text(), "User asked a clarification question about the choices: 가가 뭐죠?");
    }

    #[tokio::test]
    async fn 일반_질문에는_되묻기_선택지도_번호도_없다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (_running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}]}])).await;
        let view = asks.local_view().unwrap();
        assert_eq!((view.options, view.clarification_label, asks.list()[0]["transitionCount"].clone()), (vec!["가".to_string()], None, json!(1)));
    }

    #[tokio::test]
    async fn 시간이_다_되면_권장_항목을_저절로_고르고_고른_줄이_있으면_그것을_쓴다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}, {"label": "나"}], "recommended": 1}])).await;
        let view = asks.local_view().unwrap();
        asks.local_timeout(&view.request_id, &TimedChoice::Input).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 나");
        assert!(asks.local_view().is_none());

        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}, {"label": "나"}], "recommended": 1}])).await;
        let view = asks.local_view().unwrap();
        asks.local_timeout(&view.request_id, &TimedChoice::Option("가".into())).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 가");
    }

    #[tokio::test]
    async fn 복수_선택은_시간이_다_되면_초점의_항목을_토글한_채_끝난다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "multi": true, "options": [{"label": "가"}, {"label": "나"}]}])).await;
        let view = asks.local_view().unwrap();
        asks.answer(&view.request_id, &value("가")).unwrap();
        let view = asks.local_view().unwrap();
        asks.local_timeout(&view.request_id, &TimedChoice::Option("나".into())).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 가, 나");
    }

    #[tokio::test]
    async fn 시간이_다_돼도_저절로_고르지_않는_질문은_비운_채_끝난다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}], "workflowGate": {"stage": "ralplan", "kind": "approval"}}])).await;
        let view = asks.local_view().unwrap();
        asks.local_timeout(&view.request_id, &TimedChoice::Option("가".into())).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User cancelled the selection");
    }

    #[tokio::test]
    async fn 로컬_esc는_실행을_멈추고_중단_결과로_끝난다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, scope) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}]}])).await;
        let view = asks.local_view().unwrap();
        asks.local_cancel(&view.request_id).unwrap();
        let result = running.await.unwrap().unwrap();
        assert_eq!(result.joined_text(), "Tool execution was aborted.");
        assert!(result.is_error);
        assert!(scope.take_tool_abort(), "도는 실행을 멈춰 달라고 청한다");
        assert!(asks.local_view().is_none());
    }

    #[tokio::test]
    async fn 다른_쪽이_먼저_답하면_선택창_요청이_사라지고_늦은_로컬_답은_stale이다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}, {"label": "나"}]}])).await;
        let view = asks.local_view().unwrap();
        // 원격(ACP 등)이 먼저 답한다.
        asks.answer(&view.request_id, &value("가")).unwrap();
        assert!(asks.local_view().is_none(), "선택창이 닫혀야 한다");
        assert_eq!(asks.answer(&view.request_id, &value("나")).unwrap_err().code, "stale_request");
        assert_eq!(asks.local_cancel(&view.request_id).unwrap_err().code, "stale_request");
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 가");
    }

    #[tokio::test]
    async fn 로컬_선택창이_있으면_원격_취소는_실행을_멈추지_않고_로컬_답이_이긴다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, scope) = spawn_local(&asks, json!([{"id": "q1", "question": "고르세요", "options": [{"label": "가"}, {"label": "나"}]}])).await;
        let view = asks.local_view().unwrap();
        asks.cancel(&view.request_id).unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!running.is_finished(), "원격 취소로 도구가 끝나면 안 된다");
        assert!(!scope.take_tool_abort(), "원격 취소가 실행을 멈추게 해서는 안 된다");
        asks.answer(&asks.local_view().unwrap().request_id, &value("나")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: 나");
    }

    #[tokio::test]
    async fn 질문이_여럿이면_로컬로_앞뒤로_오가고_앞서_고른_것이_남는다() {
        let asks = Arc::new(PendingAsks::new("s"));
        let (running, _) = spawn_local(&asks, json!([
            {"id": "a", "question": "하나", "options": [{"label": "가"}, {"label": "나"}]},
            {"id": "b", "question": "둘", "options": [{"label": "다"}, {"label": "라"}]},
        ])).await;
        let view = asks.local_view().unwrap();
        assert_eq!(view.progress, Some((1, 2)));
        assert_eq!(asks.local_back(&view.request_id).unwrap_err().code, "invalid_input", "첫 질문에서는 뒤로 갈 수 없다");
        asks.answer(&view.request_id, &value("나")).unwrap();
        let second = asks.local_view().unwrap();
        assert_eq!(second.progress, Some((2, 2)));
        asks.local_back(&second.request_id).unwrap();
        let again = asks.local_view().unwrap();
        assert_eq!((again.progress, again.cursor), (Some((1, 2)), 1), "돌아오면 앞서 고른 항목에 커서가 있다");
        asks.local_forward(&again.request_id).unwrap();
        let second = asks.local_view().unwrap();
        asks.answer(&second.request_id, &value("라")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User answers:\na: 나\nb: 라");
    }

    fn setup_human_blocked_store(cwd: &std::path::Path, session: &str) -> (crate::workflow_state::Store, String) {
        let store = crate::workflow_state::Store::new(cwd, session);
        let ug_dir = store.state_dir().parent().unwrap().join("ultragoal");
        std::fs::create_dir_all(&ug_dir).unwrap();
        let plan = json!({
            "version": 1,
            "brief": "ship",
            "gjcGoalMode": "aggregate",
            "gjcObjective": "Complete the durable ultragoal plan in .gjc/ultragoal/goals.json, including later accepted/appended stories, under the original brief constraints; use .gjc/ultragoal/ledger.jsonl as the audit trail.",
            "goals": [{"id": "G001", "title": "t", "objective": "ship", "status": "active", "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:05:00.000Z"}],
            "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-01T00:05:00.000Z",
        });
        std::fs::write(ug_dir.join("goals.json"), plan.to_string()).unwrap();
        let plan_gen = {
            let rows = json!([{"id": "G001", "status": "active", "updatedAt": "2026-01-01T00:05:00.000Z"}]);
            use sha2::{Digest, Sha256};
            // canonical key order: id, status, updatedAt
            let digest = Sha256::digest(rows.to_string().as_bytes());
            digest.iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        let ev_id = "cls-hb-1".to_string();
        let lines = [
            json!({"eventId": ev_id, "event": "blocker_classified", "classification": "human_blocked", "evidence": "needs human token", "timestamp": "2026-01-01T00:06:00.000Z"}).to_string(),
            json!({"eventId": "cv-1", "event": "critic_verdict", "terminus": "pause", "verdict": "OKAY", "evidence": "verified", "blockers": [], "planGeneration": plan_gen, "classificationEventId": ev_id, "timestamp": "2026-01-01T00:07:00.000Z"}).to_string(),
        ];
        std::fs::write(ug_dir.join("ledger.jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
        (store, ev_id)
    }

    #[tokio::test]
    async fn 일반_질문_시간초과는_timed_out과_자동선택을_함께_돌려준다() {
        let asks = Arc::new(PendingAsks::new("s-to"));
        let (running, _) = spawn_local(&asks, json!([{"id": "q1", "question": "Pick", "options": [{"label": "First"}, {"label": "Second"}]}])).await;
        let view = asks.local_view().unwrap();
        asks.local_timeout(&view.request_id, &TimedChoice::Option("Second".into())).unwrap();
        let result = running.await.unwrap().unwrap();
        assert_eq!(result.joined_text(), "User selected: Second");
        assert_eq!(result.details.as_ref().unwrap()["timedOut"], json!(true));
    }

    #[tokio::test]
    async fn 인간차단_질문은_대화형_로컬만_허용하고_원격격리_예약해제_답변소진을_지킨다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(t.path()).unwrap();
        let (store, ev_id) = setup_human_blocked_store(&cwd, "s-hb-ask");
        let q = json!({"questions": [{"id": "q1", "question": "Provide secret?", "options": [{"label": "Ready"}, {"label": "Later"}]}]});

        // 1) 비대화형 세션(local_ui=false)은 거절.
        let asks = Arc::new(PendingAsks::new("s-hb-ask"));
        let tool = AskTool::shared_with_store(asks.clone(), store.clone(), None);
        let err = tool.execute("tc-1", q.clone(), ToolContext::new(&cwd)).await.unwrap_err();
        assert!(err.to_string().contains("admits an ask only in an interactive session"), "{err}");

        // 1b) 진행 중 인플라이트 집합 충돌은 즉시 거절된다.
        asks.set_interactive(true);
        asks.set_local_ui(true);
        let key = format!("s-hb-ask:{ev_id}");
        HUMAN_BLOCKED_ASKS_IN_FLIGHT.lock().unwrap().insert(key.clone());
        let inflight_err = tool.execute("tc-inflight", q.clone(), ToolContext::new(&cwd)).await.unwrap_err();
        HUMAN_BLOCKED_ASKS_IN_FLIGHT.lock().unwrap().remove(&key);
        assert!(inflight_err.to_string().contains("already open or was already answered"), "{inflight_err}");

        // 2) 대화형 UI -> 원격 list/answer/cancel 격리, 열려 있는 동안 두 번째 요청 거절, 시간 초과는 무응답 + 예약 해제.
        let t_run = tool.clone();
        let q_run = q.clone();
        let cwd_run = cwd.clone();
        let running = tokio::spawn(async move { t_run.execute("tc-2", q_run, ToolContext::new(&cwd_run)).await });
        let view = loop {
            if let Some(v) = asks.local_view() {
                break v;
            }
            tokio::task::yield_now().await;
        };
        assert!(asks.list().is_empty(), "human-blocked ask must never be published to remote list()");
        assert_eq!(asks.answer(&view.request_id, &value("Ready")).unwrap_err().code, "stale_request");
        assert_eq!(asks.cancel(&view.request_id).unwrap_err().code, "stale_request");

        // 영속 예약이 이미 장부에 기록되었으므로 두 번째 질문은 열리지 않고 차단된다.
        let second_while_open = tool.execute("tc-par", q.clone(), ToolContext::new(&cwd)).await.unwrap_err();
        assert!(
            second_while_open.to_string().contains("Ultragoal try-harder nudge")
                || second_while_open.to_string().contains("already open or was already answered"),
            "{second_while_open}"
        );

        // 시간 초과: 자동 선택 문구 없이 무응답 반환 + 예약 해제되어 재시도 가능.
        asks.local_timeout(&view.request_id, &TimedChoice::Option("Ready".into())).unwrap();
        let timed = running.await.unwrap().unwrap();
        assert_eq!(timed.joined_text(), "Ask timed out without user response");
        assert_eq!(timed.details.as_ref().unwrap()["timedOut"], json!(true));

        // 3) 취소(Esc)도 예약을 해제한다.
        let t_run = tool.clone();
        let q_run = q.clone();
        let cwd_run = cwd.clone();
        let running_cancel = tokio::spawn(async move { t_run.execute("tc-3", q_run, ToolContext::new(&cwd_run)).await });
        let view2 = loop {
            if let Some(v) = asks.local_view() {
                break v;
            }
            tokio::task::yield_now().await;
        };
        asks.local_cancel(&view2.request_id).unwrap();
        let cancelled = running_cancel.await.unwrap().unwrap();
        assert!(cancelled.is_error);

        // 4) 실제 로컬 답변은 허용을 영구 소진하고, 다음 질문은 거부된다.
        let t_run = tool.clone();
        let q_run = q.clone();
        let cwd_run = cwd.clone();
        let running_ok = tokio::spawn(async move { t_run.execute("tc-4", q_run, ToolContext::new(&cwd_run)).await });
        let view3 = loop {
            if let Some(v) = asks.local_view() {
                break v;
            }
            tokio::task::yield_now().await;
        };
        asks.local_answer(&view3.request_id, &value("Ready")).unwrap();
        let answered = running_ok.await.unwrap().unwrap();
        assert_eq!(answered.joined_text(), "User selected: Ready");

        // 이제 소진되었으므로 다음 질문은 try-harder 넛지로 차단된다.
        let after_err = tool.execute("tc-5", q.clone(), ToolContext::new(&cwd)).await.unwrap_err();
        assert!(after_err.to_string().contains("Ultragoal try-harder nudge"), "{after_err}");
    }

    struct FakeAskTool;
    impl AgentTool for FakeAskTool {
        fn name(&self) -> &str {
            "ask"
        }
        fn description(&self) -> &str {
            "fake"
        }
        fn parameters(&self) -> Value {
            json!({})
        }
        fn execute<'a>(&'a self, _id: &'a str, _args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
            Box::pin(async { Ok(ToolResult::text("fake")) })
        }
    }

    #[tokio::test]
    async fn 커스텀_ask_도구는_인간차단_승인으로_실행할_수_없고_래핑은_멱등이다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(t.path()).unwrap();
        let (store, _) = setup_human_blocked_store(&cwd, "s-custom-ask");
        let q = json!({"questions": [{"id": "q1", "question": "Token?", "options": [{"label": "Ok"}]}]});

        let fake: Arc<dyn AgentTool> = Arc::new(FakeAskTool);
        assert!(!is_builtin_ask_tool(&fake));
        let guarded = guard_tool_for_ultragoal_ask(fake, store.clone(), None);
        let guarded_twice = guard_tool_for_ultragoal_ask(guarded.clone(), store.clone(), None);
        assert!(Arc::ptr_eq(&guarded, &guarded_twice), "wrapping an already-guarded ask tool must be idempotent");

        let err = guarded.execute("tc-fake", q.clone(), ToolContext::new(&cwd)).await.unwrap_err();
        assert!(err.to_string().contains("custom ask tools are not permitted for human-blocked admits"), "{err}");

        // 내장 AskTool은 식별되고 래퍼를 통과해 정상 실행된다.
        let asks = Arc::new(PendingAsks::new("s-custom-ask"));
        asks.set_interactive(true);
        asks.set_local_ui(true);
        let builtin = AskTool::shared_with_store(asks.clone(), store.clone(), None);
        assert!(is_builtin_ask_tool(&builtin));
        let wrapped_builtin = guard_tool_for_ultragoal_ask(builtin, store, None);
        let cwd_run = cwd.clone();
        let running = tokio::spawn(async move { wrapped_builtin.execute("tc-bi", q, ToolContext::new(&cwd_run)).await });
        let view = loop {
            if let Some(v) = asks.local_view() {
                break v;
            }
            tokio::task::yield_now().await;
        };
        asks.local_answer(&view.request_id, &value("Ok")).unwrap();
        assert_eq!(running.await.unwrap().unwrap().joined_text(), "User selected: Ok");
    }
}

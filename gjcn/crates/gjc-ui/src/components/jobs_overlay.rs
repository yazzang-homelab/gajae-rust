//! `/monitors` 오버레이(원본 `modes/components/jobs-overlay.ts` + `jobs-overlay-model.ts`).
//!
//! monitor·cron·뒤로 넘긴 작업을 테두리 안 `SelectList`로 보여 주고, Enter는 상세, 상세에서 지우기·취소는
//! y/N 확인 목록으로 간다. 데이터와 조작은 [`JobsController`]가 공급한다(원본 `JobsOverlayController`).
//!
//! 주의: 소스 나무의 이 파일 버전은 출시 바이너리(0.20.0)와 다르다 — 상세는 필드마다 `noop` 행 하나
//! (소스 나무는 `noop` 한 덩어리에 개행 붙인다), 확인은 `No, keep it`이 먼저이고 `Yes, <행동 라벨>`이 뒤따르며,
//! 작업이 사라진 상세는 `Back (job no longer present)` 단독 행이다. 여기 구현은 바이너리 실측값을 따른다.
//!
//! 이식하지 않은 것(이유): dead-letter된 배달(`#deadLetteredDeliveries`와 `deliveryState === "failed-visible"` —
//! 이 실행기의 작업 장부는 죽은 편지 큐가 없다), `getMonitorOutput`은 상세를 열 때 한 번만 읽는다(원본도 같다.
//! 목록이나 상세가 열려 있는 동안 자동 새로고침은 없다).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef, Container};
use gjc_tui::components::{SelectItem, SelectList};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width};

use crate::components::dynamic_border::DynamicBorder;
use crate::js::sanitize_status_text;
use crate::theme_tui::get_select_list_theme;
use crate::tool_render::render_utils::shorten_path;

/// 원본 `TRUNCATE_LENGTHS` 가운데 이 화면이 쓰는 둘.
const SHORT: usize = 40;
const CONTENT: usize = 80;

/// 목록의 최대 보이는 항목 수(원본 `maxVisible = 12`).
const MAX_VISIBLE: usize = 12;

/// 원본 `JobRefKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobRefKind {
    Monitor,
    Cron,
    Folded,
}

/// 원본 `JobRef`: 목록 `value`에 싣는 작업 가리키기(`monitor:<id>`·`cron:<id>`·`folded:<enc(id)>:<enc(gen)>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobRef {
    pub kind: JobRefKind,
    pub id: String,
    /// 접힌 작업만 쓴다(그 밖에는 빈 글).
    pub generation: String,
}

impl JobRef {
    /// 원본 인코딩(`encodeURIComponent`로 세 부분을 각각 감싸 `:`로 잇는다).
    fn encode(&self) -> String {
        match self.kind {
            JobRefKind::Monitor => format!("monitor:{}", encode_part(&self.id)),
            JobRefKind::Cron => format!("cron:{}", encode_part(&self.id)),
            JobRefKind::Folded => format!("folded:{}:{}", encode_part(&self.id), encode_part(&self.generation)),
        }
    }
}

/// 자바스크립트 `encodeURIComponent`.
fn encode_part(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 자바스크립트 `decodeURIComponent`의 성공 경로(잘못된 `%` 서열은 그대로 둔다).
fn decode_part(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(a), Some(bv)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                // 이 화면이 인코딩한 값은 ASCII/퍼센트 안전 바이트뿐이라 바이트를 그대로 쓴다.
                out.push((a * 16 + bv) as char);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// 원본 `parseJobRef`: `kind` 접두와 조각 수를 본다. 접힌 것은 세대가 비면 `None`.
pub fn parse_job_ref(value: &str) -> Option<JobRef> {
    let sep = value.find(':')?;
    let (kind, rest) = (&value[..sep], &value[sep + 1..]);
    let kind = match kind {
        "monitor" => JobRefKind::Monitor,
        "cron" => JobRefKind::Cron,
        "folded" => JobRefKind::Folded,
        _ => return None,
    };
    if kind == JobRefKind::Folded {
        let gen_sep = rest.find(':')?;
        let (id, generation) = (&rest[..gen_sep], &rest[gen_sep + 1..]);
        if generation.is_empty() {
            return None;
        }
        return Some(JobRef { kind, id: decode_part(id), generation: decode_part(generation) });
    }
    Some(JobRef { kind, id: decode_part(rest), generation: String::new() })
}

/// 원본 `MonitorJobView`.
#[derive(Clone, Debug)]
pub struct MonitorView {
    pub id: String,
    pub label: String,
    pub status: String,
    /// epoch 밀리초.
    pub start_ms: u64,
    pub generation: String,
    pub backgrounded: bool,
    /// `pending`·`delivered`·`failed-visible`(이 실행기는 마지막을 만들지 않는다).
    pub delivery_state: String,
}

/// 원본 `CronJobView`.
#[derive(Clone, Debug)]
pub struct CronView {
    pub id: String,
    pub human_schedule: String,
    pub cron_expression: String,
    pub prompt: String,
    pub recurring: bool,
    /// epoch 밀리초(다음에 쏠 시각).
    pub next_fire_ms: Option<u64>,
    /// 생성 시각(epoch 밀리초). 목록은 새 것이 먼저다.
    pub created_ms: u64,
}

/// 원본 `FoldedJobView`.
#[derive(Clone, Debug)]
pub struct FoldedView {
    pub id: String,
    /// 원본 작업 `type`(`"bash"` 등).
    pub kind: String,
    pub label: String,
    pub status: String,
    pub generation: String,
    pub delivery_state: String,
    pub error_text: Option<String>,
}

/// 원본 `JobsOverlaySnapshot`.
#[derive(Clone, Debug, Default)]
pub struct JobsSnapshot {
    pub monitors: Vec<MonitorView>,
    pub crons: Vec<CronView>,
    pub folded: Vec<FoldedView>,
}

/// 원본 `JobsOverlayController`: 화면이 데이터·조작을 얻는 창구. 구현은 호출하는 쪽이다.
pub trait JobsController {
    /// 원본 `acknowledgeFailures`: 오버레이가 열릴 때 한 번 부른다.
    fn acknowledge_failures(&mut self) {}
    fn snapshot(&mut self) -> JobsSnapshot;
    /// 원본 `getMonitorOutput` — monitor 상세의 마지막 출력 줄에 쓴다.
    fn monitor_output(&mut self, _id: &str) -> String {
        String::new()
    }
    fn cancel_monitor(&mut self, _id: &str) -> bool {
        false
    }
    fn delete_cron(&mut self, _id: &str) -> bool {
        false
    }
}

/// 원본 `formatRelative`(`jobs-overlay-model.ts`): 과거는 `Nm ago`, 미래는 `in Nm`/`in Nh`, 없으면 `—`.
pub fn format_relative(now_ms: u64, at_ms: Option<u64>) -> String {
    let Some(at) = at_ms else { return "—".to_string() };
    let diff = at as i64 - now_ms as i64;
    if diff >= 0 {
        let minutes = (diff as u64 + 30_000) / 60_000;
        if minutes < 1 {
            return "now".to_string();
        }
        if minutes >= 60 {
            return format!("in {}h", minutes.div_ceil(60));
        }
        return format!("in {}m", minutes);
    }
    let minutes = ((-diff) as u64) / 60_000;
    if minutes < 1 {
        "now".to_string()
    } else {
        format!("{}m ago", minutes)
    }
}

/// 원본 `displayText`: 한 줄로 정돈(`sanitizeStatusText`)하고 탭을 공백으로, 홈 경로를 `~`로 접은 뒤 폭에 맞춰 자른다.
fn display_text(home: Option<&str>, text: &str, max: usize) -> String {
    truncate_to_width(&shorten_path(&replace_tabs(&sanitize_status_text(text)), home), max, Ellipsis::Unicode, false)
}

/// 원본 `preview`: `displayText(text, TRUNCATE_LENGTHS.CONTENT)`.
fn preview(home: Option<&str>, text: &str) -> String {
    display_text(home, text, CONTENT)
}

/// 원본 `buildJobsListItems`: monitor(새 것부터) → cron(새 것부터) → 접힌 것(읽기 전용) 순.
pub fn build_jobs_list_items(home: Option<&str>, snapshot: &JobsSnapshot) -> Vec<SelectItem> {
    let mut items = Vec::new();
    for monitor in &snapshot.monitors {
        let failed = monitor.status == "failed" || monitor.delivery_state == "failed-visible";
        items.push(SelectItem {
            value: JobRef { kind: JobRefKind::Monitor, id: monitor.id.clone(), generation: String::new() }.encode(),
            label: format!("monitor · {}", display_text(home, &monitor.label, SHORT)),
            description: Some(display_text(home, &monitor.status, SHORT)),
            hint: failed.then(|| "failed".to_string()),
            disabled: false,
        });
    }
    for cron in &snapshot.crons {
        items.push(SelectItem {
            value: JobRef { kind: JobRefKind::Cron, id: cron.id.clone(), generation: String::new() }.encode(),
            label: format!("cron · {}", display_text(home, &cron.human_schedule, SHORT)),
            description: Some(preview(home, &cron.prompt)),
            hint: None,
            disabled: false,
        });
    }
    for job in &snapshot.folded {
        let failed = job.status == "failed" || job.delivery_state == "failed-visible";
        items.push(SelectItem {
            value: JobRef { kind: JobRefKind::Folded, id: job.id.clone(), generation: job.generation.clone() }.encode(),
            label: format!("{} · {}", job.kind, display_text(home, &job.label, SHORT)),
            description: Some(display_text(home, &job.delivery_state, SHORT)),
            hint: Some(if failed { "failed".to_string() } else { "read-only".to_string() }),
            disabled: false,
        });
    }
    if items.is_empty() {
        items.push(SelectItem {
            value: "close".to_string(),
            label: "No active monitor or cron jobs".to_string(),
            description: None,
            hint: None,
            disabled: false,
        });
    }
    items
}

/// 원본 `buildJobDetailItems`: 필드마다 `noop` 행 하나(라벨=필드명, 설명=값) → 파괴 행동(monitor만
/// `cancel`, cron만 `delete`) → `Back`. 정보 행은 꺼진 게 아니라 Enter를 눌러도 아무 일도 없다(원본과 같다).
/// 작업을 찾을 수 없으면 `Back (job no longer present)` 행 하나만 돌려준다.
pub fn build_job_detail_items(home: Option<&str>, snapshot: &JobsSnapshot, reference: &JobRef, monitor_output: &str, now_ms: u64) -> Vec<SelectItem> {
    let mut info: Vec<(&'static str, String)> = Vec::new();
    let mut action: Option<(&'static str, &'static str)> = None;
    match reference.kind {
        JobRefKind::Monitor => {
            let Some(monitor) = snapshot.monitors.iter().find(|m| m.id == reference.id) else { return missing_job_items() };
            let output_line = monitor_output
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| preview(home, l))
                .unwrap_or_else(|| "(no output captured)".to_string());
            info.extend([
                ("Status", monitor.status.clone()),
                ("Label", preview(home, &monitor.label)),
                ("Started", format_relative(now_ms, Some(monitor.start_ms))),
                ("Output", output_line),
            ]);
            action = Some(("cancel", "Cancel this monitor"));
        }
        JobRefKind::Cron => {
            let Some(cron) = snapshot.crons.iter().find(|c| c.id == reference.id) else { return missing_job_items() };
            let recurring = if cron.recurring { "yes" } else { "no" };
            let schedule = if cron.human_schedule.is_empty() { cron.cron_expression.clone() } else { format!("{} ({})", cron.human_schedule, cron.cron_expression) };
            info.extend([
                ("Schedule", schedule),
                ("Recurring", recurring.to_string()),
                ("Next fire", format_relative(now_ms, cron.next_fire_ms)),
                ("Prompt", preview(home, &cron.prompt)),
            ]);
            action = Some(("delete", "Delete this cron"));
        }
        JobRefKind::Folded => {
            let Some(job) = snapshot.folded.iter().find(|j| j.id == reference.id && j.generation == reference.generation) else { return missing_job_items() };
            info.extend([
                ("Status", job.status.clone()),
                ("Kind", job.kind.clone()),
                ("Label", preview(home, &job.label)),
                ("Generation", job.generation.clone()),
            ]);
            if let Some(error) = job.error_text.as_ref().filter(|e| !e.is_empty()) {
                info.push(("Error", preview(home, error)));
            }
        }
    }
    let mut items: Vec<SelectItem> = info
        .into_iter()
        .map(|(label, value)| SelectItem { value: "noop".to_string(), label: label.to_string(), description: Some(value), hint: None, disabled: false })
        .collect();
    if let Some((value, label)) = action {
        items.push(SelectItem { value: value.to_string(), label: label.to_string(), description: None, hint: None, disabled: false });
    }
    items.push(SelectItem { value: "back".to_string(), label: "Back".to_string(), description: None, hint: None, disabled: false });
    items
}
/// 작업이 스냅샷에서 사라진 상세(원본 `Back (job no longer present)` 단독 행).
fn missing_job_items() -> Vec<SelectItem> {
    vec![SelectItem { value: "back".to_string(), label: "Back (job no longer present)".to_string(), description: None, hint: None, disabled: false }]
}

/// 원본 `buildConfirmItems`: 기본 선택은 `No, keep it`, 그 아래 `Yes, <행동 라벨>`(`Yes, cancel this monitor` 등).
fn build_confirm_items(action_label: &str) -> Vec<SelectItem> {
    vec![
        SelectItem { value: "no".to_string(), label: "No, keep it".to_string(), description: None, hint: None, disabled: false },
        SelectItem { value: "yes".to_string(), label: format!("Yes, {action_label}"), description: None, hint: None, disabled: false },
    ]
}

/// 원본 `JobsOverlayView`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Detail,
    Confirm,
}

/// 원본 `JobsOverlayAction`.
#[derive(Clone, Copy)]
enum Action {
    CancelMonitor,
    DeleteCron,
}

impl Action {
    /// 확인 항목 `Yes, …`에 붙는 소문자 시작 행동 라벨(원본 `Yes, cancel this monitor`·`Yes, delete this cron`).
    fn label(self) -> &'static str {
        match self {
            Action::CancelMonitor => "cancel this monitor",
            Action::DeleteCron => "delete this cron",
        }
    }
}

/// 안쪽 `SelectList`가 올리는 사건(`on_select`/`on_cancel` 콜백이 쌓고 `handle_input`이 비운다).
enum Ev {
    Select(String),
    Cancel,
}

/// 원본 `JobsOverlayComponent`: 테두리 두 줄 사이에 `SelectList` 하나를 두고 목록→상세→확인 화면을 오간다.
/// 닫기는 `on_close`가 책임진다(호출자가 자기 선택기 이벤트로 연결한다).
pub struct JobsOverlay {
    controller: Rc<RefCell<dyn JobsController>>,
    container: Container,
    list: Rc<RefCell<SelectList>>,
    view: View,
    job_ref: Option<JobRef>,
    action: Option<Action>,
    events: Rc<RefCell<VecDeque<Ev>>>,
    on_close: Box<dyn FnMut()>,
    home: Option<String>,
    _focused: bool,
}

impl JobsOverlay {
    /// 원본 `showJobsOverlay`가 거는 컴포넌트. 열릴 때 `acknowledge_failures`를 한 번 부르고 목록으로 연다.
    pub fn new(controller: Rc<RefCell<dyn JobsController>>, on_close: Box<dyn FnMut()>) -> Rc<RefCell<Self>> {
        controller.borrow_mut().acknowledge_failures();
        let events = Rc::new(RefCell::new(VecDeque::new()));
        let list = Self::make_list(Vec::new(), &events);
        let overlay = Self {
            controller,
            container: Container::new(),
            list,
            view: View::List,
            job_ref: None,
            action: None,
            events,
            on_close,
            home: std::env::var("HOME").ok(),
            _focused: false,
        };
        let overlay = Rc::new(RefCell::new(overlay));
        overlay.borrow_mut().render_list();
        overlay
    }

    /// 한 뷰의 `SelectList`를 만든다(원본이 뷰마다 새 목록을 붙이는 것과 같다).
    fn make_list(items: Vec<SelectItem>, events: &Rc<RefCell<VecDeque<Ev>>>) -> Rc<RefCell<SelectList>> {
        let list = SelectList::new(items, MAX_VISIBLE, Rc::new(get_select_list_theme), Default::default());
        let list = Rc::new(RefCell::new(list));
        {
            let events = events.clone();
            list.borrow_mut().on_select = Some(Box::new(move |item: &SelectItem| {
                events.borrow_mut().push_back(Ev::Select(item.value.clone()));
            }));
        }
        {
            let events = events.clone();
            list.borrow_mut().on_cancel = Some(Box::new(move || {
                events.borrow_mut().push_back(Ev::Cancel);
            }));
        }
        list
    }

    /// 원본 `#rebuild`의 모양: DynamicBorder + SelectList + DynamicBorder.
    fn rebuild(&mut self, items: Vec<SelectItem>) {
        self.list = Self::make_list(items, &self.events);
        self.container.clear();
        self.container.add_child(Rc::new(RefCell::new(DynamicBorder::new(None))));
        self.container.add_child(self.list.clone() as ComponentRef);
        self.container.add_child(Rc::new(RefCell::new(DynamicBorder::new(None))));
    }

    /// 원본 `#renderList`.
    fn render_list(&mut self) {
        self.view = View::List;
        self.action = None;
        self.job_ref = None;
        let snapshot = self.controller.borrow_mut().snapshot();
        self.rebuild(build_jobs_list_items(self.home.as_deref(), &snapshot));
    }

    /// 원본 `#renderDetail`(이미 잡은 참조로 다시 그림 — 스냅샷에서 사라졌으면 목록으로).
    fn render_detail(&mut self) {
        let Some(reference) = self.job_ref.clone() else {
            self.render_list();
            return;
        };
        self.view = View::Detail;
        self.action = None;
        let mut controller = self.controller.borrow_mut();
        let snapshot = controller.snapshot();
        let output = if reference.kind == JobRefKind::Monitor { controller.monitor_output(&reference.id) } else { String::new() };
        let items = build_job_detail_items(self.home.as_deref(), &snapshot, &reference, &output, now_ms());
        drop(controller);
        if items.is_empty() {
            self.render_list();
            return;
        }
        self.rebuild(items);
    }

    /// 원본 `#startConfirm`: 상세에서 파괴 행동을 골랐을 때의 y/N 확인.
    fn start_confirm(&mut self, action: Action) {
        if self.job_ref.is_none() {
            return;
        }
        self.action = Some(action);
        self.view = View::Confirm;
        self.rebuild(build_confirm_items(action.label()));
    }

    /// 원본 `#confirm`의 실행 몸통.
    fn execute(&mut self) {
        let (Some(action), Some(reference)) = (self.action, &self.job_ref) else { return };
        let mut controller = self.controller.borrow_mut();
        match action {
            Action::CancelMonitor => {
                controller.cancel_monitor(&reference.id);
            }
            Action::DeleteCron => {
                controller.delete_cron(&reference.id);
            }
        }
    }

    /// 원본 `#close`의 호출자 쪽 몸통(선택기를 닫는다).
    fn close(&mut self) {
        (self.on_close)();
    }

    /// 원본 `#handleListSelect`.
    fn select_list_item(&mut self, value: &str) {
        if value == "close" {
            self.close();
            return;
        }
        let Some(reference) = parse_job_ref(value) else { return };
        match reference.kind {
            JobRefKind::Monitor | JobRefKind::Cron | JobRefKind::Folded => {
                self.job_ref = Some(reference);
                self.render_detail();
            }
        }
    }

    /// 원본 `#handleDetailSelect`.
    fn select_detail_item(&mut self, value: &str) {
        match value {
            "back" => self.render_list(),
            "delete" => self.start_confirm(Action::DeleteCron),
            "cancel" => self.start_confirm(Action::CancelMonitor),
            _ => {}
        }
    }

    /// 원본 `#handleConfirmSelect`: `yes`는 실행 뒤 목록으로, `no`는 상세로 돌아간다.
    fn select_confirm_item(&mut self, value: &str) {
        match value {
            "yes" => {
                self.execute();
                self.render_list();
            }
            "no" => self.render_detail(),
            _ => {}
        }
    }

    /// 쌓인 안쪽 사건 하나를 적용한다(원본의 콜백 분기와 같다).
    fn apply(&mut self, ev: Ev) {
        match ev {
            Ev::Select(value) => match self.view {
                View::List => self.select_list_item(&value),
                View::Detail => self.select_detail_item(&value),
                View::Confirm => self.select_confirm_item(&value),
            },
            // 원본: 목록·상세의 Esc는 닫기, 확인의 Esc는 상세로 돌아간다.
            Ev::Cancel => match self.view {
                View::List | View::Detail => self.close(),
                View::Confirm => self.render_detail(),
            },
        }
    }
}

/// epoch 밀리초(원본 `Date.now()`).
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Component for JobsOverlay {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    /// 원본에서 초점은 안쪽 `SelectList`다: 입력은 그 목록에 맡기고 쌓인 사건을 바로 적용한다.
    fn handle_input(&mut self, data: &str) -> bool {
        self.list.borrow_mut().handle_input(data);
        loop {
            let ev = self.events.borrow_mut().pop_front();
            let Some(ev) = ev else { break };
            self.apply(ev);
        }
        true
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self._focused = focused;
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "JobsOverlayComponent"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::sanitize::strip_ansi;
    use std::cell::Cell;

    /// 원본 `JobsOverlayController`의 시험용 장부.
    struct Fake {
        snap: JobsSnapshot,
        cancelled: Rc<RefCell<Vec<String>>>,
        deleted: Rc<RefCell<Vec<String>>>,
        acked: Rc<Cell<bool>>,
    }

    impl JobsController for Fake {
        fn acknowledge_failures(&mut self) {
            self.acked.set(true);
        }
        fn snapshot(&mut self) -> JobsSnapshot {
            self.snap.clone()
        }
        fn cancel_monitor(&mut self, id: &str) -> bool {
            self.cancelled.borrow_mut().push(id.to_string());
            true
        }
        fn delete_cron(&mut self, id: &str) -> bool {
            self.deleted.borrow_mut().push(id.to_string());
            true
        }
    }

    fn snapshot() -> JobsSnapshot {
        JobsSnapshot {
            monitors: vec![
                MonitorView { id: "bg_2".into(), label: "[monitor:shell] tail -f".into(), status: "running".into(), start_ms: 1_000, generation: "job:2".into(), backgrounded: false, delivery_state: "pending".into() },
                MonitorView { id: "bg_1".into(), label: "/home/u/a.log".into(), status: "failed".into(), start_ms: 500, generation: "job:1".into(), backgrounded: false, delivery_state: "delivered".into() },
            ],
            crons: vec![CronView { id: "c1".into(), human_schedule: "every 5 minutes".into(), cron_expression: "*/5 * * * *".into(), prompt: "run the check\nnow".into(), recurring: true, next_fire_ms: Some(1_000_000), created_ms: 100 }],
            folded: vec![FoldedView { id: "bg_9".into(), kind: "bash".into(), label: "sleep 99".into(), status: "running".into(), generation: "job:9".into(), delivery_state: "pending".into(), error_text: None }],
        }
    }

    fn overlay(snap: JobsSnapshot) -> (Rc<RefCell<JobsOverlay>>, Rc<RefCell<Vec<String>>>, Rc<RefCell<Vec<String>>>, Rc<Cell<bool>>, Rc<Cell<u32>>) {
        crate::theme_state::configure("/nonexistent-themes", crate::theme_state::ThemeEnv { get: std::rc::Rc::new(|_| None), is_macos: false });
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
        let cancelled = Rc::new(RefCell::new(Vec::new()));
        let deleted = Rc::new(RefCell::new(Vec::new()));
        let acked = Rc::new(Cell::new(false));
        let closed = Rc::new(Cell::new(0u32));
        let closed2 = closed.clone();
        let fake: Rc<RefCell<dyn JobsController>> = Rc::new(RefCell::new(Fake { snap, cancelled: cancelled.clone(), deleted: deleted.clone(), acked: acked.clone() }));
        let o = JobsOverlay::new(fake, Box::new(move || closed2.set(closed2.get() + 1)));
        (o, cancelled, deleted, acked, closed)
    }

    fn texts(o: &mut JobsOverlay, width: usize) -> Vec<String> {
        o.render(width).iter().map(|l| strip_ansi(l)).collect()
    }

    #[test]
    fn 빈_장부는_닫기_항목_하나() {
        let items = build_jobs_list_items(None, &JobsSnapshot::default());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "close");
        assert_eq!(items[0].label, "No active monitor or cron jobs");
    }

    #[test]
    fn 목록_순서와_꼬리표() {
        let items = build_jobs_list_items(Some("/home/u"), &snapshot());
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].value, "monitor:bg_2");
        assert_eq!(items[0].label, "monitor · [monitor:shell] tail -f");
        assert_eq!(items[0].description.as_deref(), Some("running"));
        assert_eq!(items[0].hint, None);
        assert_eq!(items[1].value, "monitor:bg_1");
        assert_eq!(items[1].label, "monitor · ~/a.log");
        assert_eq!(items[1].hint.as_deref(), Some("failed"));
        assert_eq!(items[2].value, "cron:c1");
        assert_eq!(items[2].label, "cron · every 5 minutes");
        assert_eq!(items[2].description.as_deref(), Some("run the check now"));
        assert_eq!(items[3].value, "folded:bg_9:job%3A9");
        assert_eq!(items[3].label, "bash · sleep 99");
        assert_eq!(items[3].description.as_deref(), Some("pending"));
        assert_eq!(items[3].hint.as_deref(), Some("read-only"));
    }

    #[test]
    fn 참조_인코딩_왕복() {
        assert_eq!(parse_job_ref("monitor:bg_1"), Some(JobRef { kind: JobRefKind::Monitor, id: "bg_1".into(), generation: String::new() }));
        assert_eq!(parse_job_ref("cron:x"), Some(JobRef { kind: JobRefKind::Cron, id: "x".into(), generation: String::new() }));
        assert_eq!(parse_job_ref("folded:bg_9:job%3A9"), Some(JobRef { kind: JobRefKind::Folded, id: "bg_9".into(), generation: "job:9".into() }));
        assert_eq!(parse_job_ref("folded:bg_9:"), None);
        assert_eq!(parse_job_ref("close"), None);
        assert_eq!(parse_job_ref("other:a"), None);
    }

    #[test]
    fn 상대시각_모양() {
        assert_eq!(format_relative(100, None), "—");
        assert_eq!(format_relative(1_000_000, Some(1_000_000)), "now");
        assert_eq!(format_relative(1_000_000, Some(1_029_000)), "now");
        assert_eq!(format_relative(1_000_000, Some(1_030_000)), "in 1m");
        assert_eq!(format_relative(1_000_000, Some(1_000_000 + 61 * 60_000)), "in 2h");
        assert_eq!(format_relative(1_000_000, Some(1_000_000 - 59_999)), "now");
        assert_eq!(format_relative(1_000_000, Some(1_000_000 - 120_000)), "2m ago");
    }

    #[test]
    fn 상세_행_모양() {
        let snap = snapshot();
        let monitor = JobRef { kind: JobRefKind::Monitor, id: "bg_2".into(), generation: String::new() };
        let items = build_job_detail_items(None, &snap, &monitor, "first\nlast line\n", 1_000_000);
        // 필드마다 noop 행 하나: 라벨=필드명, 설명=값.
        assert_eq!(items.len(), 6);
        assert_eq!(items[0].value, "noop");
        assert_eq!(items[0].label, "Status");
        assert_eq!(items[0].description.as_deref(), Some("running"));
        assert!(!items[0].disabled, "정보 행은 선택은 되지만 Enter를 눌러도 아무 일도 없다");
        assert_eq!(items[1].label, "Label");
        assert_eq!(items[1].description.as_deref(), Some("[monitor:shell] tail -f"));
        assert_eq!(items[2].label, "Started");
        assert_eq!(items[3].label, "Output");
        assert_eq!(items[3].description.as_deref(), Some("last line"));
        assert_eq!(items[4].value, "cancel");
        assert_eq!(items[4].label, "Cancel this monitor");
        assert_eq!(items[5].value, "back");
        assert_eq!(items[5].label, "Back");

        let cron = JobRef { kind: JobRefKind::Cron, id: "c1".into(), generation: String::new() };
        let items = build_job_detail_items(None, &snap, &cron, "", 0);
        assert_eq!(items.len(), 6);
        assert_eq!(items[0].label, "Schedule");
        assert_eq!(items[0].description.as_deref(), Some("every 5 minutes (*/5 * * * *)"));
        assert_eq!(items[1].label, "Recurring");
        assert_eq!(items[1].description.as_deref(), Some("yes"));
        assert_eq!(items[2].label, "Next fire");
        assert_eq!(items[3].label, "Prompt");
        assert_eq!(items[3].description.as_deref(), Some("run the check now"));
        assert_eq!(items[4].value, "delete");
        assert_eq!(items[4].label, "Delete this cron");

        let folded = JobRef { kind: JobRefKind::Folded, id: "bg_9".into(), generation: "job:9".into() };
        let items = build_job_detail_items(None, &snap, &folded, "", 0);
        assert_eq!(items.len(), 5, "접힌 것은 파괴 행동 없이 필드 넷 + 돌아가기");
        assert_eq!(items[0].label, "Status");
        assert_eq!(items[1].label, "Kind");
        assert_eq!(items[1].description.as_deref(), Some("bash"));
        assert_eq!(items[3].label, "Generation");
        assert_eq!(items[4].value, "back");

        let gone = JobRef { kind: JobRefKind::Monitor, id: "missing".into(), generation: String::new() };
        let items = build_job_detail_items(None, &snap, &gone, "", 0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "back");
        assert_eq!(items[0].label, "Back (job no longer present)");
    }

    #[test]
    fn 열림부터_확인까지의_흐름() {
        let (o, cancelled, _deleted, acked, _closed) = overlay(snapshot());
        assert!(acked.get(), "열릴 때 acknowledge_failures를 부른다");
        let mut o = o.borrow_mut();
        let lines = texts(&mut o, 80);
        assert_eq!(lines.len(), 6);
        assert!(lines[1].contains("monitor · [monitor:shell]"), "{lines:?}");
        // monitor 행에서 Enter → 상세.
        o.handle_input("\r");
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("Status"), "{joined}");
        assert!(joined.contains("running"), "{joined}");
        assert!(joined.contains("Cancel this monitor"), "{joined}");
        assert!(joined.contains("Back"), "{joined}");
        // 정보 행(noop)에서 Enter는 아무 일도 없다.
        o.handle_input("\r");
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("Status"), "noop 행의 Enter는 그대로 상세 {joined}");
        assert!(cancelled.borrow().is_empty());
        // "Cancel this monitor"까지 네 칸 내리고 Enter → 확인 화면.
        for _ in 0..4 {
            o.handle_input("\x1b[B");
        }
        o.handle_input("\r");
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("No, keep it"), "{joined}");
        assert!(joined.contains("Yes, cancel this monitor"), "{joined}");
        // 기본은 No — 한 칸 내려 Yes를 누르면 취소 실행하고 목록으로.
        o.handle_input("\x1b[B");
        o.handle_input("\r");
        assert_eq!(&*cancelled.borrow(), &vec!["bg_2".to_string()]);
        let lines = texts(&mut o, 80);
        assert!(lines[1].contains("monitor · [monitor:shell]"), "{lines:?}");
    }

    #[test]
    fn 확인에서_esc는_상세로_돌아간다() {
        let (o, cancelled, _d, _a, closed) = overlay(snapshot());
        let mut o = o.borrow_mut();
        o.handle_input("\r"); // monitor 상세
        for _ in 0..4 {
            o.handle_input("\x1b[B");
        }
        o.handle_input("\r"); // "Cancel this monitor" → 확인
        o.handle_input("\x1b"); // Esc → 상세 복귀
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("Status"), "{joined}");
        assert!(!joined.contains("Yes, cancel this monitor"), "{joined}");
        assert!(cancelled.borrow().is_empty());
        // 상세에서 Esc → 닫기.
        o.handle_input("\x1b");
        assert_eq!(closed.get(), 1);
    }

    #[test]
    fn cron_삭제_흐름() {
        let (o, _c, deleted, _a, _closed) = overlay(snapshot());
        let mut o = o.borrow_mut();
        // 세 번째 항목(cron)으로 이동.
        o.handle_input("\x1b[B");
        o.handle_input("\x1b[B");
        o.handle_input("\r");
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("every 5 minutes (*/5 * * * *)"), "{joined}");
        // "Delete this cron"까지 네 칸 내리고 Enter → 확인 화면.
        for _ in 0..4 {
            o.handle_input("\x1b[B");
        }
        o.handle_input("\r");
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("Yes, delete this cron"), "{joined}");
        // 기본 "No, keep it"에서 Enter → 상세로.
        o.handle_input("\r");
        assert!(deleted.borrow().is_empty());
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("Delete this cron"), "{joined}");
        // 다시 확인 화면 → Yes → 삭제 후 목록.
        for _ in 0..4 {
            o.handle_input("\x1b[B");
        }
        o.handle_input("\r");
        o.handle_input("\x1b[B");
        o.handle_input("\r");
        assert_eq!(&*deleted.borrow(), &vec!["c1".to_string()]);
        let joined = texts(&mut o, 80).join("\n");
        assert!(joined.contains("cron · every 5 minutes"), "삭제 후 목록으로 {joined}");
    }

    #[test]
    fn 빈_목록에서_enter는_닫는다() {
        let (o, _c, _d, _a, closed) = overlay(JobsSnapshot::default());
        let mut o = o.borrow_mut();
        o.handle_input("\r");
        assert_eq!(closed.get(), 1);
    }
}

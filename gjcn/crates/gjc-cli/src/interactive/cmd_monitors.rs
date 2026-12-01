//! `/monitors` 슬래시 명령과 `app.jobs.open`(Alt+J) 키(원본 `selector-controller.ts` `showJobsOverlay`, 내장 명령은
//! `slash-commands/builtin-registry.ts`의 `monitors` 항목).
//!
//! 세션 스코프의 작업 장부(`SessionScope::jobs`, 원본 `AsyncJobManager`)와 크론 장부(`gjc_tools::cron` 확장, 원본
//! `CronStore`)를 `JobsOverlay`가 요구하는 `JobsController` 모양으로 연결한다. 원본의 `JobsObserver`가 하던
//! 스냅샷 투영·실패 래치는 필요한 몫만 여기서 계산한다(배달 줄 멤버십은 `JobView::pending_delivery`).
//!
//! 이식하지 않은 것(이유): 오버레이가 열려 있는 동안 작업 변화를 따라가는 `JobsObserver` 구독 갱신(원본도 첫 열기
//! 스냅샷만 그리고 갱신은 목록으로 돌아갈 때 뿐이라 보이는 차이가 없다), dead-letter 배달 행(이 실행기의 장부에는
//! 죽은 편지가 없다), `failed-visible` 배달 상태.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gjc_core::jobs::{JobHub, JobView, Status};
use gjc_ui::components::jobs_overlay::{CronView, FoldedView, JobsController, JobsOverlay, JobsSnapshot, MonitorView};

use super::driver::App;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;

/// 원본 `JobsOverlayController` 구현: 세션 스코프의 장부 둘을 읽고 조작한다.
struct ScopeJobs {
    hub: Option<Arc<JobHub>>,
    cron: Option<gjc_tools::cron::CronStore>,
}

/// 원본 `getJobsSnapshot`의 `deliveryState`: 도는 중이거나 아직 알리지 않은 몫이 남았으면 `pending`, 아니면 `delivered`.
/// `failed-visible`(배달 실패)는 이 실행기 장부에 없다.
fn delivery_state(job: &JobView) -> &'static str {
    if job.status == Status::Running || job.pending_delivery { "pending" } else { "delivered" }
}

impl JobsController for ScopeJobs {
    /// 원본 `JobsObserver.getSnapshot()`에서 오버레이가 쓰는 몫: monitor(새 것부터) → cron(새 것부터) → 접힌 것.
    /// 접힌 판정은 원본과 같다: `backgrounded`이거나, 끝났는데 아직 배달되지 않은(`delivered`가 아닌) 작업.
    fn snapshot(&mut self) -> JobsSnapshot {
        let mut snap = JobsSnapshot::default();
        if let Some(hub) = &self.hub {
            let jobs = hub.all_jobs();
            let folded: Vec<&JobView> = jobs.iter().filter(|j| j.backgrounded || (j.status != Status::Running && delivery_state(j) != "delivered")).collect();
            let folded_keys: HashSet<(&str, &str)> = folded.iter().map(|j| (j.id.as_str(), j.generation.as_str())).collect();
            let mut monitors: Vec<&JobView> = jobs.iter().filter(|j| j.monitor && !j.backgrounded && !folded_keys.contains(&(j.id.as_str(), j.generation.as_str()))).collect();
            monitors.sort_by_key(|j| std::cmp::Reverse(j.start));
            snap.monitors = monitors
                .into_iter()
                .map(|j| MonitorView { id: j.id.clone(), label: j.label.clone(), status: j.status.as_str().to_string(), start_ms: j.start, generation: j.generation.clone(), backgrounded: j.backgrounded, delivery_state: delivery_state(j).to_string() })
                .collect();
            snap.folded = folded
                .into_iter()
                // 원본 `entry.kind`는 작업 `type`으로 여기서는 monitor·bash 모두 `bash`다.
                .map(|j| FoldedView { id: j.id.clone(), kind: "bash".to_string(), label: j.label.clone(), status: j.status.as_str().to_string(), generation: j.generation.clone(), delivery_state: delivery_state(j).to_string(), error_text: j.error_text.clone() })
                .collect();
        }
        if let Some(cron) = &self.cron {
            let mut crons = cron.snapshots();
            crons.sort_by_key(|c| std::cmp::Reverse(c.created_at));
            snap.crons = crons
                .into_iter()
                .map(|c| CronView { id: c.id, human_schedule: c.human, cron_expression: c.cron_expression, prompt: c.prompt, recurring: c.recurring, next_fire_ms: c.next_fire_at, created_ms: c.created_at })
                .collect();
        }
        snap
    }

    /// 원본 `getMonitorOutput`: 모은 출력 전체(화면은 마지막 비어 있지 않은 줄만 쓴다).
    fn monitor_output(&mut self, id: &str) -> String {
        self.hub.as_ref().and_then(|hub| hub.read_output_since(id, 0)).map(|s| s.text).unwrap_or_default()
    }

    /// 원본 `cancelMonitor` → `asyncJobManager.cancel`.
    fn cancel_monitor(&mut self, id: &str) -> bool {
        self.hub.as_ref().is_some_and(|hub| hub.cancel(id))
    }

    /// 원본 `deleteCronJob`.
    fn delete_cron(&mut self, id: &str) -> bool {
        self.cron.as_ref().is_some_and(|cron| cron.delete(id))
    }
}

/// 원본 `showJobsOverlay`(또는 그 별칭 경로 `app.jobs.open`): 입력창 자리에 오버레이를 건다.
pub(super) fn monitors(app: &mut App, rt: &mut Runtime) {
    let scope = rt.cfg.scope.clone();
    let controller = ScopeJobs {
        hub: scope.as_ref().map(|s| s.jobs().clone()),
        cron: scope
            .as_ref()
            .and_then(|s| s.extension(gjc_tools::cron::EXTENSION_KEY))
            .and_then(|a| a.downcast::<gjc_tools::cron::CronStore>().ok())
            .map(|c| (*c).clone()),
    };
    let events = app.selector_events();
    let overlay = JobsOverlay::new(
        Rc::new(RefCell::new(controller)),
        Box::new(move || {
            events.borrow_mut().push_back(SelectorEvent::Cancel);
        }),
    );
    // 오버레이는 스스로를 초점 대상으로 쓴다(안쪽 SelectList로 입력을 넘기는 것은 컴포넌트가 한다).
    let focus = overlay.clone();
    app.open_selector(overlay, focus, Box::new(|app, ev| {
        if let SelectorEvent::Cancel = ev {
            app.close_selector();
        }
    }));
}

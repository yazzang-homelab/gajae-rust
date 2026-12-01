//! 백그라운드 활동 표시줄(원본 `interactive-mode.ts`의 `tallyBackgroundActivity`·`resolveActivityIndicatorMessage`·
//! `syncActivityIndicator`)과 그 부속:
//! - `fold:` 안내 줄 — 원본 `agent-session.ts`가 steer 접힘 성공 때 `emitNotice("info", …, "fold")`로 내는
//!   `Folded {label} into background job {id} so your message can be handled now.`.
//! - `app.tool.backgroundFold` 두 번 누르기 — 원본 `input-controller.ts` `handleForegroundToolBackgroundFold`.
//! - 상태줄 작업 칸 — 원본 `JobsObserver.getSnapshot`의 `activeMonitorCount`·`activeCronCount`·`foldedJobs`·`worstState`
//!   + `tool-status-header.ts`의 `N job running`.
//!
//! 원본은 `TasksAggregator.onChange`/`JobsObserver.onChange`가 변할 때마다 `syncActivityIndicator`를 불렀다. 여기서는
//! 두 장부(`SessionScope`의 `JobHub`·하위 에이전트 `Hub`)의 watch 구독을 `pump`·`TuiPort::handle`이 기울이고,
//! 새 변경이 있을 때 같은 순서로 다시 고친다.
//!
//! 이식하지 않은 것(이유): `failed-visible` 배달 상태·실패 래치(이 실행기 장부에는 죽은 편지·배달 실패가 없다;
//! `worst_state`는 "아직 배달 안 낸 실패"로 근사), `#activityIndicatorSuspensions`(대화상자 중 표시줄 떼기 — 이
//! 실행기의 선택기는 활동 표시줄을 가리지 않는다).

use std::collections::HashSet;
use std::sync::Arc;

use gjc_core::jobs::{JobHub, JobView, Status};
use gjc_tui::keybindings::with_keybindings;
use gjc_ui::status_line::types::JobsSnapshot as StatusJobs;

use super::app::Shared;
use super::driver::App;

/// 원본 `BackgroundActivityTally`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub subagents: usize,
    pub background_bash: usize,
    pub monitors: usize,
}

impl Tally {
    pub fn any(&self) -> bool {
        self.subagents + self.background_bash + self.monitors > 0
    }
}

/// 원본 `tallyBackgroundActivity`의 조건 그대로: `metadata.monitor` → monitor, 아니고 `backgrounded` → background bash.
/// 원본의 `type:"task"`+`metadata.subagent` 몫은 이 실행기의 하위 에이전트 장부(`subagent::Hub`)가 따로 쥐므로
/// `running_subagents`로 받는다.
pub fn tally(running: &[JobView], running_subagents: usize) -> Tally {
    let mut t = Tally { subagents: running_subagents, ..Default::default() };
    for j in running {
        if j.monitor {
            t.monitors += 1;
        } else if j.backgrounded {
            t.background_bash += 1;
        }
    }
    t
}

/// 원본 `resolveActivityIndicatorMessage`: 앞마당이 바쁘면 `Working… · 1 monitor`, 아니면 `Background: 1 monitor…`.
pub fn resolve_message(foreground_active: bool, activity: &Tally, foreground_message: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if activity.subagents > 0 {
        parts.push(format!("{} subagent{}", activity.subagents, if activity.subagents == 1 { "" } else { "s" }));
    }
    if activity.background_bash > 0 {
        parts.push(format!("{} background bash", activity.background_bash));
    }
    if activity.monitors > 0 {
        parts.push(format!("{} monitor{}", activity.monitors, if activity.monitors == 1 { "" } else { "s" }));
    }
    if foreground_active {
        return Some(if parts.is_empty() { foreground_message.to_string() } else { format!("{foreground_message} · {}", parts.join(", ")) });
    }
    (!parts.is_empty()).then(|| format!("Background: {}…", parts.join(", ")))
}

/// 원본 `getJobsSnapshot`의 `deliveryState`: 도는 중이거나 아직 알리지 않은 몫이 남았으면 `pending`.
fn delivered(job: &JobView) -> bool {
    !(job.status == Status::Running || job.pending_delivery)
}

/// `app.tool.backgroundFold` 이중 눌러놓기 창(원본 `BACKGROUND_FOLD_DOUBLE_PRESS_MS`).
const FOLD_DOUBLE_PRESS_MS: u64 = 750;

/// 활동 표시줄·상태줄 작업 칸이 바뀌었는지 재는 서명.
pub type Sig = (usize, usize, usize, usize, usize, usize, bool);

/// `job_feed`의 결과 한 조각.
pub struct JobsFeed {
    pub tally: Tally,
    pub status_jobs: StatusJobs,
    /// 도는 비-monitor 작업 수(원본 `N job running`).
    pub running_jobs: usize,
    pub sig: Sig,
}

impl Shared {
    /// 세션 작업 장부·하위 에이전트 장부·크론 장부를 엮는다(원본 `JobsObserver`·`TasksAggregator` 생성 자리).
    /// 장부가 없으면(비세션 실행) 활동 표시줄은 앞마당 문구만 보인다.
    pub fn bind_activity(&self, hub: Option<Arc<JobHub>>, subs: Option<Arc<crate::subagent::Hub>>, cron: Option<gjc_tools::cron::CronStore>) {
        *self.jobs_rx.borrow_mut() = hub.as_ref().map(|h| h.subscribe());
        *self.subs_rx.borrow_mut() = subs.as_ref().map(|h| h.subscribe());
        *self.jobs_hub.borrow_mut() = hub;
        *self.subs_hub.borrow_mut() = subs;
        *self.cron_store.borrow_mut() = cron;
    }

    /// 장부 구독의 새 변경을 본다(있으면 본 것으로 치고 `feed_dirty`·`fold_scan_due`를 켠다).
    pub fn take_activity_bump(&self) -> bool {
        let mut bumped = false;
        if let Some(rx) = self.jobs_rx.borrow_mut().as_mut()
            && rx.has_changed().unwrap_or(false)
        {
            rx.borrow_and_update();
            bumped = true;
        }
        if let Some(rx) = self.subs_rx.borrow_mut().as_mut()
            && rx.has_changed().unwrap_or(false)
        {
            rx.borrow_and_update();
            bumped = true;
        }
        if bumped {
            self.feed_dirty.set(true);
            self.fold_scan_due.set(true);
        }
        bumped
    }

    /// 원본 `#activeBackgroundActivity`: 도는 작업을 세 조건으로 잰다.
    pub fn activity_tally(&self) -> Tally {
        let running = self.jobs_hub.borrow().as_ref().map(|h| h.running_jobs()).unwrap_or_default();
        let subs = self.subs_hub.borrow().as_ref().map(|h| h.running_ids().len()).unwrap_or_default();
        tally(&running, subs)
    }

    /// 원본 `foregroundActive = #foregroundActivity || (!#foregroundTurnSettled && session.isStreaming)`
    /// (`busy`가 실행 중=streaming에 대응한다).
    fn foreground_active(&self) -> bool {
        self.foreground.get() || (!self.foreground_settled.get() && self.busy.get())
    }

    /// 원본 `ensureLoadingAnimation`: 실행이 일을 시작해 앞마당 문구 자리로 돌린다.
    pub fn ensure_working(&self) {
        self.foreground_settled.set(false);
        self.foreground.set(true);
        self.sync_activity_indicator();
    }

    /// 원본 `setWorkingMessage`+`ensureLoadingAnimation`: 대기 문구를 올리고 활동 표시줄을 맞춘다.
    pub fn show_working(&self, message: &str) {
        *self.working_base.borrow_mut() = Some(message.to_string());
        self.ensure_working();
    }

    /// 원본 `setWorkingMessage(undefined)`(실행이 끝날 때 기본 문구로 되돌린다).
    pub fn clear_working_message(&self) {
        *self.working_base.borrow_mut() = None;
    }

    /// 원본 `syncActivityIndicator`: 앞마당 문구와 백그라운드 몫을 합친 활동 표시줄을 정한다.
    /// 압축·재시도 로더가 떠 있으면(원본 `autoCompactionLoader`·`retryLoader`) 건드리지 않는다.
    pub fn sync_activity_indicator(&self) {
        if self.compacting.get() || self.retry_pending() {
            return;
        }
        let base = self.working_base.borrow().clone().unwrap_or_else(|| self.default_working_message());
        match resolve_message(self.foreground_active(), &self.activity_tally(), &base) {
            Some(message) => {
                self.loader_clear_after_paint.set(false);
                if let Some(l) = self.loader.borrow().as_ref() {
                    l.borrow_mut().set_message(&message);
                    (self.request)();
                    return;
                }
                let l = self.make_loader(&message, true);
                let mut s = self.status.borrow_mut();
                s.clear();
                s.add_child(l.clone());
                *self.loader.borrow_mut() = Some(l);
                (self.request)();
            }
            None => self.clear_loader(),
        }
    }

    /// 원본 `JobsObserver.getSnapshot` 몫 + `tool-status-header.ts`의 `N job running`.
    pub fn job_feed(&self) -> JobsFeed {
        let all = self.jobs_hub.borrow().as_ref().map(|h| h.all_jobs()).unwrap_or_default();
        let running: Vec<JobView> = all.iter().filter(|j| j.status == Status::Running).cloned().collect();
        let running_subs = self.subs_hub.borrow().as_ref().map(|h| h.running_ids().len()).unwrap_or_default();
        let tally = tally(&running, running_subs);
        // 원본 `activeMonitors`: 도는 monitor 중 뒤로 넘기지 않은 것.
        let active_monitors = running.iter().filter(|j| j.monitor && !j.backgrounded).count();
        let crons = self.cron_store.borrow().as_ref().map(|c| c.snapshots().len()).unwrap_or_default();
        // 원본 `foldedJobs`: 뒤로 넘긴 것 전부 + 끝났는데 아직 배달되지 않은 것. 각 항목은 `backgrounded` 여부다.
        let folded: Vec<bool> = all.iter().filter(|j| j.backgrounded || (j.status != Status::Running && !delivered(j))).map(|j| j.backgrounded).collect();
        // 원본 `hasUnacknowledgedFailure`의 이 실행기 근사: 뒤로 넘긴·monitor 작업의 실패가 아직 배달되지 않은가.
        let failed_unack = all.iter().any(|j| j.status == Status::Failed && (j.backgrounded || j.monitor) && j.pending_delivery);
        let running_folded = running.iter().any(|j| j.backgrounded);
        let worst_state = if failed_unack {
            "failed"
        } else if active_monitors > 0 || crons > 0 || running_folded {
            "running"
        } else {
            "none"
        };
        let status_jobs = StatusJobs { active_monitor_count: active_monitors as f64, active_cron_count: crons as f64, folded_jobs: Some(folded.clone()), worst_state: worst_state.to_string() };
        let running_jobs = running.iter().filter(|j| !j.monitor).count();
        JobsFeed {
            tally,
            status_jobs,
            running_jobs,
            sig: (tally.subagents, tally.background_bash, tally.monitors, crons, folded.iter().filter(|b| **b).count(), running_jobs, failed_unack),
        }
    }

    /// steer로 새로 접힌 작업마다 `fold:` 안내 줄을 대화에 단다(원본 `emitNotice(…, "fold")`의 `source: message` 형태).
    /// `fold_scan_due`가 켜져 있을 때만 장부를 훑는다(`take_activity_bump`이 켠다).
    pub fn announce_steer_folds(&self) {
        if !self.fold_scan_due.replace(false) {
            return;
        }
        let Some(hub) = self.jobs_hub.borrow().clone() else { return };
        let mut announced = self.fold_announced.borrow_mut();
        let mut present: HashSet<(String, String)> = HashSet::new();
        let mut chat = self.chat.borrow_mut();
        for j in hub.all_jobs() {
            present.insert((j.id.clone(), j.generation.clone()));
            if j.fold_reason != Some("steer") {
                continue;
            }
            if announced.insert((j.id.clone(), j.generation.clone())) {
                chat.show_status(&format!("fold: Folded {} into background job {} so your message can be handled now.", j.label, j.id));
            }
        }
        // 밀려난 작업의 표지는 버린다(같은 id+generation은 다시 오지 않는다).
        announced.retain(|k| present.contains(k));
    }

    /// 원본 `hasForegroundBashBackgroundRequestHandler`: 접을 수 있는 앞마당 명령이 도는가.
    pub fn has_foldable(&self) -> bool {
        self.jobs_hub.borrow().as_ref().is_some_and(|h| h.has_foldable())
    }

    /// 원본 `requestForegroundBashBackground("chord")`.
    pub fn fold_foreground_chord(&self) -> bool {
        self.jobs_hub.borrow().as_ref().is_some_and(|h| h.fold_foreground("chord").is_ok())
    }
}

impl App {
    /// 원본 `TasksAggregator.onChange` + `JobsObserver.onChange`: 장부가 바뀌면 활동 표시줄과 상태줄 작업 칸을 새로 고친다.
    /// `pump`이 매 틱 부른다(장부가 없거나 바뀐 게 없으면 바로 돌아온다).
    pub fn sync_job_activity(&mut self) {
        let dirty = self.shared.feed_dirty.replace(false);
        let bumped = self.shared.take_activity_bump();
        if !dirty && !bumped {
            return;
        }
        let feed = self.shared.job_feed();
        if feed.sig != self.shared.activity_sig.get() {
            self.shared.activity_sig.set(feed.sig);
            self.shared.sync_activity_indicator();
            {
                let mut d = self.status_data.borrow_mut();
                d.jobs = feed.status_jobs;
                d.subagent_count = feed.tally.subagents as f64;
                d.running_background_jobs = feed.running_jobs;
            }
            self.dirty.set(true);
        }
        // 쉬는 동안 생긴 steer 접힘은 도구 이벤트가 없어 여기서 바로 알린다(실행 중에는 `TuiPort::handle`이 상자 뒤에 단다).
        if !self.shared.busy.get() {
            self.shared.announce_steer_folds();
        }
    }

    /// 원본 `handleForegroundToolBackgroundFold`(input-controller.ts): 접기 키를 두 번 눌러야 앞마당 명령을 뒤로 넘긴다.
    pub fn handle_foreground_tool_background_fold(&mut self) {
        if !self.shared.has_foldable() {
            self.shared.fold_key_at.set(None);
            return;
        }
        let now = self.now_ms();
        if self.shared.fold_key_at.get().is_none_or(|at| now.saturating_sub(at) > FOLD_DOUBLE_PRESS_MS) {
            self.shared.fold_key_at.set(Some(now));
            let keys = with_keybindings(|kb| kb.get_keys("app.tool.backgroundFold"));
            self.shared.chat.borrow_mut().show_status(&format!("Press {} again to fold supported foreground bash into a background job", keys.join(" / ")));
            return;
        }
        self.shared.fold_key_at.set(None);
        if self.shared.fold_foreground_chord() {
            self.shared.chat.borrow_mut().show_status("Folding foreground bash into a quiet background job…");
        } else {
            self.shared.chat.borrow_mut().show_warning("No supported foreground tool can be folded. Use managed async bash/auto-background; raw Ctrl+Z/bg is not supported inside the TUI.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(monitor: bool, backgrounded: bool) -> JobView {
        JobView { id: "bg_1".into(), label: "x".into(), status: Status::Running, generation: "job:1".into(), start: 0, monitor, backgrounded, fold_reason: None, pending_delivery: false, error_text: None, result_text: None, end: None }
    }

    #[test]
    fn 몫은_monitor를_먼저_세고_backgrounded를_잔여로_잰다() {
        let jobs = vec![job(true, true), job(true, false), job(false, true), job(false, false)];
        let t = tally(&jobs, 2);
        assert_eq!((t.subagents, t.background_bash, t.monitors), (2, 1, 2), "monitor이면서 backgrounded인 작업은 monitor로만 센다(원본 순서)");
    }

    #[test]
    fn 표시줄_문구는_앞마당과_몫을_합친다() {
        let none = Tally::default();
        assert_eq!(resolve_message(true, &none, "Working…"), Some("Working…".to_string()));
        assert_eq!(resolve_message(false, &none, "Working…"), None, "활동이 없으면 줄이 없습니다");
        let t = Tally { subagents: 1, background_bash: 1, monitors: 1 };
        assert_eq!(resolve_message(false, &t, "Working…"), Some("Background: 1 subagent, 1 background bash, 1 monitor…".to_string()));
        assert_eq!(resolve_message(true, &t, "Working…"), Some("Working… · 1 subagent, 1 background bash, 1 monitor".to_string()));
        let two = Tally { subagents: 0, background_bash: 2, monitors: 2 };
        assert_eq!(resolve_message(false, &two, "W"), Some("Background: 2 background bash, 2 monitors…".to_string()), "bash는 복수형이 없고 monitor는 붙습니다");
        let subs = Tally { subagents: 2, background_bash: 0, monitors: 0 };
        assert_eq!(resolve_message(true, &subs, "W"), Some("W · 2 subagents".to_string()));
    }
}

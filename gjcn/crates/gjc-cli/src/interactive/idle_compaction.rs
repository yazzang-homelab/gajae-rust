//! 쉬는 동안의 압축(원본 `event-controller.ts`의 `#scheduleIdleCompaction`·`#cancelIdleCompaction`와 `runIdleCompaction`).
//!
//! 실행이 끝나면(`agent_end`) 화면 포트가 예약을 청하고, 실행 묶음이 쉴 때 [`arm`]이 설정(`compaction.idleEnabled`·
//! `idleThresholdTokens`·`idleTimeoutSeconds`)과 입력창·맥락 크기를 보고 시각을 잡는다. 새 실행의 시작과 자동 압축의 시작·끝은
//! 예약을 지운다(원본과 같이 압축이 끝난 뒤 다시 잡지 않는다). 시각이 되면 [`run`]이 조건을 다시 본 뒤 유지보수를 돌린다.

use std::time::Instant;

use super::app::TuiPort;
use super::driver::App;
use crate::runtime::Runtime;

/// 화면 포트가 청한 예약을 받아 시각을 잡는다. 청이 없으면 아무것도 하지 않는다(지난 예약은 이미 지워졌거나 그대로 간다).
pub fn arm(app: &mut App, rt: &Runtime) {
    if !app.shared.idle_compaction_requested.take() {
        return;
    }
    app.shared.idle_compaction.set(None);
    // 원본: 압축이 도는 중이거나 입력창에 글이 있으면 잡지 않는다.
    if app.shared.compacting.get() || !app.editor.borrow().inner.get_text().trim().is_empty() {
        return;
    }
    if let Some((threshold, wait)) = rt.idle_compaction_plan() {
        app.shared.idle_compaction.set(Some((Instant::now() + wait, threshold)));
    }
}

/// 잡은 시각이 지났는가.
pub fn due(app: &App) -> bool {
    app.shared.idle_compaction.get().is_some_and(|(at, _)| Instant::now() >= at)
}

/// 시각이 된 예약을 푼다: 조건(쉬는 중·압축 중 아님·입력창 비움·맥락이 잡을 때의 임계 이상)을 다시 보고 유지보수를 돌린다.
/// 압축하는 동안 받은 입력은 압축 끝 처리기가 줄에 세운다. 줄의 맨 앞 글을 돌려주면 부르는 쪽이 새 프롬프트로 연다.
pub async fn run(app: &mut App, rt: &mut Runtime) -> Option<String> {
    let (_, threshold) = app.shared.idle_compaction.take()?;
    if app.shared.busy.get() || app.shared.compacting.get() || !app.editor.borrow().inner.get_text().trim().is_empty() || rt.current_context_tokens() < threshold {
        return None;
    }
    // 원본은 스트리밍이 아니라서 Esc는 압축 중의 `abortCompaction`만 한다: 바쁜 표시 없이 취소 토큰만 새로 둔다.
    app.cancel = gjc_core::Cancel::new();
    let cancel = app.cancel.clone();
    let mut port = TuiPort { shared: app.shared.clone() };
    app.drive(rt.run_idle_compaction(&cancel, &mut port)).await;
    if rt.take_handed_off() {
        super::cmd_session::after_auto_handoff(app, rt).await;
    } else {
        super::cmd_session::flush_after_handoff(app, rt);
    }
    app.update_chrome();
    app.refresh_status(rt);
    app.take_queued()
}

//! 대화형 루트 세션의 SDK endpoint(원본 `sdk/bus`의 `session_start`·`session_switch`·`session_branch`·종료 처리기: `bus/index.ts:5136,5259,10307-10323,10439-10451`).
//!
//! 호스트 코어(`host_core.rs`)를 TUI 루프에 얹는다(설계 `appclone/tui-host-design.md` 권장안 C): 네트워크는 tokio 워커, 프로토콜 State는 이 스레드다.
//! 쉴 때는 `host_idle`이 코어의 일(원격 제어 반영·압축·내보내기·줄에 선 원격 프롬프트 고르기)을 하고, 실행 중에는 화면 구동기(`App::drive`)가
//! 매 틱 수신함을 비운다. 세션을 바꾸는 명령(`/new`·`/resume`·`/fork`·`/drop`)은 앞 세션의 endpoint를 내리고 새 세션으로 다시 연다.

use std::sync::atomic::Ordering;

use gjc_session::ModelRegistry;

use super::app::TuiPort;
use super::driver::App;
use crate::args::Args;
use crate::host::hostcore::{Dispatch, HostCore, Idle};
use crate::runtime::Runtime;

/// 원본 `sdk/host/host.ts:216-217`: `GJC_SDK_DISABLE=1`이면 endpoint를 열지 않는다. 저장되지 않는 세션(`--no-session`)도 연다 수 없다(호스트의 요구).
/// 서브에이전트(`bus/index.ts:5122-5124`)는 이 대화형 진입을 거치지 않는다.
pub fn eligible(rt: &Runtime) -> bool {
    std::env::var("GJC_SDK_DISABLE").map_or(true, |v| v != "1") && rt.session.is_some()
}

/// SIGTERM·SIGHUP을 받으면 `app.shutdown`을 세운다(설계 F-5; SIGINT는 편집기가 Ctrl+C로 받으므로 받지 않는다).
pub fn watch_signals(app: &App) {
    use tokio::signal::unix::{SignalKind, signal};
    let flag = app.shutdown.clone();
    // 종료 코드: 원본 0.20.0 TUI는 SIGTERM이면 0, SIGHUP이면 postmortem의 129(128+1)로 끝난다(2026-11-23 실측).
    for (kind, code) in [(SignalKind::terminate(), 0), (SignalKind::hangup(), 129)] {
        if let Ok(mut sig) = signal(kind) {
            let (flag, exit) = (flag.clone(), app.shutdown_exit.clone());
            tokio::spawn(async move {
                sig.recv().await;
                exit.store(code, Ordering::Relaxed);
                flag.store(true, Ordering::Relaxed);
            });
        }
    }
}

impl App {
    /// endpoint를 연다(`session_start`). 실패하면 화면에 오류를 띄우고 endpoint 없이 계속한다.
    pub async fn open_endpoint(&mut self, rt: &mut Runtime) {
        if !eligible(rt) {
            return;
        }
        let registry = match ModelRegistry::load(&self.paths) {
            Ok(registry) => registry,
            Err(e) => return self.shared.chat.borrow_mut().show_error(&format!("SDK endpoint disabled: {e}")),
        };
        let discovery = Some(tokio::task::spawn_blocking(registry.local_discovery()));
        let args = Args { api_key: self.api_key.clone(), ..Args::default() };
        let steer = self.shared.queues.clone();
        match HostCore::open(rt, &args, &self.paths, &self.cwd, registry, discovery, Some(steer)).await {
            Ok(mut core) => {
                core.external_effects = true;
                self.inbox = Some(core.take_inbox());
                self.host = Some(core);
            }
            Err(e) => self.shared.chat.borrow_mut().show_error(&format!("SDK endpoint disabled: {e}")),
        }
    }

    /// endpoint를 내린다: 수락기를 끊고 색인 등록을 풀고 파일을 지운다(원본 `stopSession`). 연결은 끊긴다.
    pub async fn close_endpoint(&mut self, rt: &mut Runtime) {
        self.inbox = None;
        if let Some(core) = self.host.take() {
            core.close(rt).await;
        }
    }

    /// 세션이 바뀌었으면(`/new`·`/resume`·`/fork`·`/drop`) 앞 세션을 먼저 내리고 새 세션을 올린다(원본 `rotateSessionAuthority`: A를 내리고 B를 게시).
    pub async fn rotate_endpoint(&mut self, rt: &mut Runtime, before: Option<String>) {
        let now = rt.session.as_ref().map(|s| s.session_id().to_string());
        if before == now {
            // 같은 세션이면 endpoint는 그대로고, 명령이 바꾼 모델·생각 수준·cwd·맥락만 맞춘다.
            if let Some(core) = self.host.as_mut() {
                core.sync_from_runtime(rt);
            }
            return;
        }
        self.close_endpoint(rt).await;
        self.open_endpoint(rt).await;
    }

    /// 쉴 때 호스트가 할 일. 줄에 선 원격 실행이 있으면 화면에 올리고(원본 `applyInjectedUserSubmission`) 그 실행을 돌려준다.
    pub async fn host_idle(&mut self, rt: &mut Runtime) -> Option<Dispatch> {
        let mut core = self.host.take()?;
        let mut port = TuiPort { shared: self.shared.clone() };
        let found = loop {
            let had_ops = core.has_runtime_ops();
            let idle = self.drive(core.idle_work(rt)).await;
            rt.flush_goal_effects(&mut port);
            if had_ops {
                // 원격 제어(`model.set`·`thinking.set`·`mode.goal.operate`…)를 상태줄과 배지에 반영한다.
                super::pickers::sync_status(self, rt);
            }
            match idle {
                Ok(Idle::Again) => continue,
                Ok(Idle::Run(dispatch)) => break Some(*dispatch),
                Ok(Idle::Wait) => break None,
                Err(e) => {
                    self.shared.chat.borrow_mut().show_error(&format!("SDK endpoint closed: {e}"));
                    self.inbox = None;
                    core.close(rt).await;
                    return None;
                }
            }
        };
        self.host = Some(core);
        let dispatch = found?;
        if let Some(text) = HostCore::injected_text(&dispatch) {
            // 직접 입력한 것처럼 사용자 메시지를 올리고 이력(↑)에 넣는다.
            self.shared.chat.borrow_mut().add_user_message(&text, false);
            self.shared.chat.borrow_mut().optimistic = Some(text.clone());
            self.editor.borrow_mut().inner.add_to_history(&text);
        }
        Some(dispatch)
    }
}

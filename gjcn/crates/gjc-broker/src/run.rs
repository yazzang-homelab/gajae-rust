//! 프로세스 진입: `gjcn sdk broker-internal --agent-dir <d>`(분리 기동)와 `gjcn sdk broker run [--agent-dir <d>]`(전경 감독자용).
//! 원본 `commands/sdk.ts`의 `runSdkInternal(…, publicBrokerRun)`(1866-2434)을 옮겼다.
//!
//! 종료 코드
//! - SIGTERM 143, SIGINT 130(시작 중이든 서비스 중이든 같다).
//! - `broker run`: 다른 브로커가 소유하면 1(은퇴시키지 않는다), 시작 실패 1, 소유를 잃었거나 하트비트를 갱신하지 못해 내려가면 1, `broker.shutdown`이면 0.
//! - `broker-internal`: 경합에서 져도 0(호출자는 승자의 discovery를 기다린다). 사유는 `broker.startup-failure.json`에 남긴다.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::signal::unix::{SignalKind, signal};

use crate::discovery::{
    write_startup_exit_record, write_startup_exit_record_detailed, write_startup_failure_marker,
    write_startup_failure_marker_detailed,
};
use crate::lock_refusal::{STARTUP_LOCK_REFUSED_REASON, current_spawn_attempt_nonce};
use crate::{Broker, BrokerSettings, ExitMode, ExitReason, StartOutcome, StopRequest, guard_operational_dir};

const EXIT_SIGINT: i32 = 130;
const EXIT_SIGTERM: i32 = 143;

/// 이미 설치한 SIGTERM·SIGINT 수신기에서 먼저 오는 신호 이름.
struct Signals {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
}

impl Signals {
    fn install() -> std::io::Result<Signals> {
        Ok(Signals { term: signal(SignalKind::terminate())?, int: signal(SignalKind::interrupt())? })
    }

    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.term.recv() => "SIGTERM",
            _ = self.int.recv() => "SIGINT",
        }
    }
}

fn signal_code(name: &str) -> i32 {
    if name == "SIGINT" { EXIT_SIGINT } else { EXIT_SIGTERM }
}

fn static_signal(name: &str) -> &'static str {
    if name == "SIGINT" { "SIGINT" } else { "SIGTERM" }
}

/// 브로커를 띄워 끝까지 돌리고 종료 코드를 돌려준다. `public_run`이면 감독자용 `broker run`이다.
pub async fn run_broker(agent_dir: PathBuf, public_run: bool) -> i32 {
    let name = if public_run { "gjcn sdk broker run" } else { "gjcn sdk broker-internal" };
    if let Err(message) = guard_operational_dir(&agent_dir) {
        eprintln!("{name}: {message}");
        return 1;
    }
    let mut signals = match Signals::install() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{name}: cannot install signal handlers: {e}");
            return 1;
        }
    };
    // 원본 `consumeBrokerRestartEnvironment`: 일회용 자격은 자손을 띄우기 전에 읽고 지운다.
    let (restart_request_id, restart_deadline_at) = match consume_restart_environment() {
        Ok(pair) => pair,
        Err(message) => {
            eprintln!("{name}: {message}");
            let _ = write_startup_failure_marker(&agent_dir, &message, 1);
            return 1;
        }
    };
    let mut settings = BrokerSettings::new(agent_dir.clone());
    settings.restart_request_id = restart_request_id;
    settings.restart_deadline_at = restart_deadline_at;
    // 분리 기동한 브로커만 버려지면 스스로 내려간다. 감독자가 돌리는 서비스는 오래 살아야 한다.
    settings.reap_when_abandoned = !public_run;
    let broker = Broker::new(settings);
    let started_at = std::time::Instant::now();
    let starting = {
        let broker = Arc::clone(&broker);
        tokio::spawn(async move { broker.start().await })
    };
    tokio::pin!(starting);
    let mut pending_signal: Option<&'static str> = None;
    let started = loop {
        tokio::select! {
            joined = &mut starting => break joined,
            sig = signals.next(), if pending_signal.is_none() => {
                pending_signal = Some(static_signal(sig));
                broker.abort_startup();
            }
        }
    };
    let outcome = match started {
        Ok(outcome) => outcome,
        Err(join) => Err(format!("broker startup task failed: {join}")),
    };
    match outcome {
        Err(message) => {
            if let Some(sig) = pending_signal {
                let _ = write_startup_exit_record(&agent_dir, "startup-signal", signal_code(sig), Some(sig), started_at.elapsed().as_millis() as u64);
                return signal_code(sig);
            }
            let refusal = broker.last_lock_refusal();
            let refusal_code = refusal.as_ref().map(|r| r.code);
            let nonce = current_spawn_attempt_nonce();
            if refusal_code.is_some() {
                let _ = write_startup_exit_record_detailed(
                    &agent_dir,
                    STARTUP_LOCK_REFUSED_REASON,
                    1,
                    None,
                    started_at.elapsed().as_millis() as u64,
                    refusal_code,
                    nonce.as_deref(),
                );
            }
            let _ = write_startup_failure_marker_detailed(&agent_dir, &message, 1, refusal_code, nonce.as_deref());
            eprintln!("{name}: SDK broker startup failed: {message}");
            1
        }
        Ok(StartOutcome::Yielded(_)) => {
            if let Some(sig) = pending_signal {
                let _ = write_startup_exit_record(&agent_dir, "startup-signal", signal_code(sig), Some(sig), started_at.elapsed().as_millis() as u64);
                return signal_code(sig);
            }
            // 경합에서 졌다. `broker run`은 감독자가 남의 브로커를 자기 것으로 착각하지 않도록 실패로, 분리 기동은 조용히 0으로 끝낸다.
            let exit_code = if public_run { 1 } else { 0 };
            let _ = write_startup_failure_marker(&agent_dir, "Another broker owns the lock/discovery; this broker exited as the race loser.", exit_code);
            if public_run {
                eprintln!("{name}: another SDK broker already owns {}.", agent_dir.display());
            }
            exit_code
        }
        Ok(StartOutcome::Owned) => serve(&broker, &mut signals, pending_signal, public_run, name).await,
    }
}

async fn serve(broker: &Arc<Broker>, signals: &mut Signals, pending_signal: Option<&'static str>, public_run: bool, name: &str) -> i32 {
    let signal_name = match pending_signal {
        Some(sig) => Some(sig),
        None => {
            tokio::select! {
                _ = broker.completion() => None,
                sig = signals.next() => Some(static_signal(sig)),
            }
        }
    };
    if let Some(sig) = signal_name {
        broker.stop(StopRequest::Signal(sig)).await;
        broker.completion().await;
        return signal_code(sig);
    }
    // 감독자가 재시작할 수 있도록, 소유를 잃었거나 하트비트를 갱신하지 못해 내려간 서비스는 실패로 끝낸다. 요청된 정지는 정상 종료다.
    let terminal = broker.terminal();
    if public_run && (terminal.map(|t| t.mode) != Some(ExitMode::OwnedRoot) || terminal.map(|t| t.reason) == Some(ExitReason::HeartbeatRenewalBlocked)) {
        let (mode, reason) = terminal.map_or(("unknown", "unknown"), |t| (t.mode.as_str(), t.reason.as_str()));
        eprintln!("{name}: SDK broker stopped abnormally ({mode}: {reason}).");
        return 1;
    }
    0
}

/// 원본 `consumeBrokerRestartEnvironment`(sdk.ts 1833-1858): 요청 ID는 `[A-Za-z0-9_-]{1,256}`, 기한은 1~16자리 숫자이며 미래여야 한다.
/// 기한이 있는데 ID가 없거나 형식이 틀리면 승계 시작을 거절한다. 기한은 시작 때 의도 파일의 `expiresAt`과 대조한다.
fn consume_restart_environment() -> Result<(Option<String>, Option<u64>), String> {
    let request = std::env::var("GJC_BROKER_RESTART_REQUEST").ok();
    let deadline = std::env::var("GJC_BROKER_RESTART_DEADLINE").ok();
    // SAFETY: 시작 직후 한 번, 다른 스레드가 환경 변수를 만지기 전이다.
    unsafe {
        std::env::remove_var("GJC_BROKER_RESTART_REQUEST");
        std::env::remove_var("GJC_BROKER_RESTART_DEADLINE");
    }
    let request_id = request.filter(|r| crate::discovery::is_restart_token(r));
    let mut deadline_at = None;
    if let Some(deadline) = deadline {
        let parsed = deadline.parse::<u64>().ok().filter(|d| (1..=16).contains(&deadline.len()) && deadline.bytes().all(|b| b.is_ascii_digit()) && *d > crate::now_ms());
        if request_id.is_none() || parsed.is_none() {
            return Err("Invalid SDK broker restart deadline; refusing successor startup.".into());
        }
        deadline_at = parsed;
    }
    Ok((request_id, deadline_at))
}

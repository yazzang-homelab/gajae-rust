//! 버려진 브로커의 자기 정리. 원본 `broker.ts`의 `#sessionHostLiveness`·`#reapSelfIfAbandoned`(3918-4001)를 옮겼다.
//!
//! 분리 기동(autostart)한 브로커만 켠다. 감독자가 돌리는 `broker run`은 스스로 내려가지 않는다(감독자가 정상 종료로 읽기 때문).
//! 시계는 색인이 "살아 있는 세션 호스트가 없다"고 증명하고, 붙은 클라이언트도 열린 spawn 권한도 없을 때만 돈다.
//! 살아 있는 호스트·붙은 클라이언트·애매한 판독 하나라도 있으면 시계가 풀린다.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gjc_sdk_state::index::{self, Event};
use gjc_sdk_state::now_ms as state_now_ms;
use gjc_sdk_state::process::process_incarnation;
use serde_json::Value;

/// 원본 `BROKER_ABANDONED_GRACE_DEFAULT_MS`.
pub const ABANDONED_GRACE_DEFAULT_MS: u64 = 120_000;

/// 색인이 증명하는 세션 호스트 상황(원본 `#sessionHostLiveness`의 반환).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostLiveness {
    Live,
    Absent,
    Unknown,
}

/// 원본 `observeProcessIncarnation`의 세 갈래. `Absent`는 OS가 확인해 준 부재(`ESRCH`)만, 나머지 애매함은 모두 `Unknown`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observed {
    Present(String),
    Absent,
    Unknown,
}

/// 실제 프로세스 표로 pid를 관찰한다.
pub fn observe_process(pid: f64) -> Observed {
    if !pid.is_finite() || pid <= 0.0 || pid.fract() != 0.0 || pid > i32::MAX as f64 {
        return Observed::Unknown;
    }
    // SAFETY: 신호 0은 프로세스 존재만 확인한다.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return Observed::Absent;
    }
    match process_incarnation(pid) {
        Some(incarnation) => Observed::Present(incarnation),
        None => Observed::Unknown,
    }
}

/// 색인 행 하나의 판정에 필요한 값.
#[derive(Clone, Debug)]
pub struct HostRow {
    pub endpoint_generation: f64,
    pub live: bool,
    pub pid: f64,
    /// `hostIncarnation ?? processIncarnation`.
    pub recorded_incarnation: Option<String>,
}

/// 원본 `#sessionHostLiveness`의 판정부(색인 읽기 뒤). `observe`로 OS 조사를 주입한다.
pub fn liveness_of(rows: &[HostRow], observe: &dyn Fn(f64) -> Observed) -> HostLiveness {
    for row in rows {
        if row.endpoint_generation <= 0.0 {
            continue;
        }
        if row.live {
            return HostLiveness::Live;
        }
        match observe(row.pid) {
            Observed::Unknown => return HostLiveness::Unknown,
            Observed::Absent => continue,
            Observed::Present(incarnation) => {
                let Some(recorded) = row.recorded_incarnation.as_deref() else { return HostLiveness::Unknown };
                if incarnation == recorded {
                    return HostLiveness::Live;
                }
                // pid가 이제 다른 프로세스를 가리킨다: 등록한 호스트는 사라졌다.
            }
        }
    }
    HostLiveness::Absent
}

fn stamp(path: &Path) -> Option<(u64, u64, i64, i64)> {
    std::fs::metadata(path).ok().map(|m| (m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

/// 색인 파일을 잠금 없이 읽어 identity 행을 모은다. 로그·스냅샷의 stat이 같으면 이전에 읽은 이벤트를 다시 쓴다
/// (원본 `refreshIfChanged`처럼 매 틱 파일을 다시 읽지 않는다). 읽을 수 없으면 `None`.
type FileStamp = Option<(u64, u64, i64, i64)>;

#[derive(Default)]
pub struct IndexWatch {
    sig: Option<(FileStamp, FileStamp)>,
    events: Vec<Event>,
}

impl IndexWatch {
    pub fn rows(&mut self, agent_dir: &Path) -> Option<Vec<HostRow>> {
        let sig = (stamp(&index::log_file(agent_dir)), stamp(&index::snapshot_file(agent_dir)));
        if self.sig.as_ref() != Some(&sig) {
            let scan = index::scan(agent_dir).ok()?;
            if scan.diagnosis.status == index::Status::Unsupported {
                return None;
            }
            self.events = scan.snapshot_events.into_iter().chain(scan.valid_log_events).collect();
            self.sig = Some(sig);
        }
        let projection = index::reduce_events(&self.events, state_now_ms(), agent_dir, None);
        let text = |v: &Option<Value>| v.as_ref().and_then(Value::as_str).map(str::to_string);
        Some(
            projection
                .identities
                .iter()
                .map(|row| HostRow { endpoint_generation: row.endpoint_generation, live: row.live, pid: row.pid, recorded_incarnation: text(&row.host_incarnation).or_else(|| text(&row.process_incarnation)) })
                .collect(),
        )
    }
}

/// 버려짐 시계(원본 `#abandonedAt`와 `#reapSelfIfAbandoned`의 결정부).
#[derive(Default)]
pub struct AbandonClock {
    abandoned_at: Option<Instant>,
}

impl AbandonClock {
    /// 한 번 관찰한다. 시계가 처음 켜지면 거짓, 유예를 넘겼으면 참(= 지금 내려가라). 조건이 하나라도 깨지면 시계를 푼다.
    pub fn observe(&mut self, liveness: HostLiveness, attached_client: bool, open_spawn_authority: bool, now: Instant, grace: Duration) -> bool {
        if liveness != HostLiveness::Absent || attached_client || open_spawn_authority {
            self.abandoned_at = None;
            return false;
        }
        match self.abandoned_at {
            None => {
                self.abandoned_at = Some(now);
                false
            }
            Some(since) => now.duration_since(since) >= grace,
        }
    }

    /// 재시작한 세대는 이전 세대가 켠 시계를 물려받지 않는다.
    pub fn reset(&mut self) {
        self.abandoned_at = None;
    }

    pub fn armed(&self) -> bool {
        self.abandoned_at.is_some()
    }
}

/// 색인 읽기와 OS 관찰을 합친 실제 판정(blocking). 색인을 읽지 못하면 `Unknown`(원본: 경고 후 unknown).
pub fn session_host_liveness(agent_dir: &Path, watch: &mut IndexWatch) -> HostLiveness {
    match watch.rows(agent_dir) {
        Some(rows) => liveness_of(&rows, &observe_process),
        None => HostLiveness::Unknown,
    }
}

/// 시험·진단용: 이 agent-dir의 색인 위치.
pub fn index_log(agent_dir: &Path) -> PathBuf {
    index::log_file(agent_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(generation: f64, live: bool, pid: f64, recorded: Option<&str>) -> HostRow {
        HostRow { endpoint_generation: generation, live, pid, recorded_incarnation: recorded.map(str::to_string) }
    }

    #[test]
    fn live_row_means_live_and_generation_zero_is_ignored() {
        let never = |_: f64| Observed::Unknown;
        assert_eq!(liveness_of(&[row(1.0, true, 5.0, None)], &never), HostLiveness::Live);
        assert_eq!(liveness_of(&[row(0.0, true, 5.0, None)], &never), HostLiveness::Absent);
        assert_eq!(liveness_of(&[], &never), HostLiveness::Absent);
    }

    #[test]
    fn dead_row_is_absence_only_when_the_os_confirms_it() {
        assert_eq!(liveness_of(&[row(1.0, false, 5.0, Some("linux:1"))], &|_| Observed::Absent), HostLiveness::Absent);
        assert_eq!(liveness_of(&[row(1.0, false, 5.0, Some("linux:1"))], &|_| Observed::Unknown), HostLiveness::Unknown, "애매한 판독은 죽음의 증거가 아니다");
        assert_eq!(liveness_of(&[row(1.0, false, 5.0, Some("linux:1"))], &|_| Observed::Present("linux:1".into())), HostLiveness::Live, "신선도는 지났지만 같은 프로세스");
        assert_eq!(liveness_of(&[row(1.0, false, 5.0, Some("linux:1"))], &|_| Observed::Present("linux:2".into())), HostLiveness::Absent, "pid 재사용");
        assert_eq!(liveness_of(&[row(1.0, false, 5.0, None)], &|_| Observed::Present("linux:2".into())), HostLiveness::Unknown, "기록 없는 incarnation은 판단 보류");
    }

    #[test]
    fn clock_runs_only_while_absence_is_confirmed_and_nobody_is_attached() {
        let grace = Duration::from_secs(120);
        let t0 = Instant::now();
        let mut clock = AbandonClock::default();
        assert!(!clock.observe(HostLiveness::Absent, false, false, t0, grace), "첫 관찰은 시계만 켠다");
        assert!(clock.armed());
        assert!(!clock.observe(HostLiveness::Absent, false, false, t0 + Duration::from_secs(119), grace));
        assert!(clock.observe(HostLiveness::Absent, false, false, t0 + Duration::from_secs(121), grace));
        // 붙은 클라이언트가 있으면 시계가 풀리고 다시 처음부터 센다.
        assert!(!clock.observe(HostLiveness::Absent, true, false, t0 + Duration::from_secs(122), grace));
        assert!(!clock.armed());
        assert!(!clock.observe(HostLiveness::Absent, false, false, t0 + Duration::from_secs(123), grace));
        assert!(!clock.observe(HostLiveness::Unknown, false, false, t0 + Duration::from_secs(400), grace), "애매하면 풀린다");
        assert!(!clock.armed());
        assert!(!clock.observe(HostLiveness::Live, false, false, t0 + Duration::from_secs(401), grace));
        assert!(!clock.observe(HostLiveness::Absent, false, true, t0 + Duration::from_secs(402), grace), "열린 spawn 권한도 풀린다");
    }

    #[test]
    fn real_process_observation() {
        let me = f64::from(std::process::id());
        assert!(matches!(observe_process(me), Observed::Present(i) if i.starts_with("linux:")));
        assert_eq!(observe_process(0.0), Observed::Unknown);
        // 존재할 수 없는 pid(상한 근처)는 부재로 확인된다.
        assert_eq!(observe_process(f64::from(i32::MAX - 1)), Observed::Absent);
    }
}

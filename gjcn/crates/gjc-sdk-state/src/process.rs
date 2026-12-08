//! 프로세스 식별. 원본 `gjc-runtime/linux-proc.ts`·`sdk/broker/process-incarnation.ts`·`config/file-lock.ts`의
//! `processStartTime`/`ownerLiveness`의 Linux 갈래.

use std::process::Command;
use std::sync::OnceLock;

/// `process.kill(pid, 0)`로 본 생사. EPERM은 살아 있다고 본다(원본 `ownerLiveness`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Liveness {
    Alive,
    Dead,
    Unknown,
}

pub fn owner_liveness(pid: f64) -> Liveness {
    if !pid.is_finite() || pid <= 0.0 || pid > i32::MAX as f64 {
        return Liveness::Unknown;
    }
    // SAFETY: 신호 0은 프로세스 존재만 확인한다.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return Liveness::Alive;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Liveness::Dead,
        Some(libc::EPERM) => Liveness::Alive,
        _ => Liveness::Unknown,
    }
}

/// 세션 색인의 `alive(pid)`: kill(pid,0)이 성공하거나 EPERM.
pub fn pid_alive(pid: f64) -> bool {
    matches!(owner_liveness(pid), Liveness::Alive)
}

/// `/proc/<pid>/stat`의 `(상태 문자, 필드 22 시작 틱)`. 원본 `parseLinuxProcIdentity`와 같은 검증.
pub fn parse_proc_stat(stat: &str) -> Option<(char, String)> {
    if stat.contains('\0') || stat.contains('\r') {
        return None;
    }
    let record = stat.strip_suffix('\n').unwrap_or(stat);
    if record.is_empty() || record.contains('\n') {
        return None;
    }
    let open = record.find(" (")?;
    let close = record.rfind(')')?;
    if open < 1 || close <= open + 1 {
        return None;
    }
    let pid_text = record.get(..open)?;
    if pid_text.starts_with('0') || pid_text.is_empty() || !pid_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let suffix = record.get(close + 1..)?;
    if !suffix.starts_with([' ', '\t']) {
        return None;
    }
    let fields: Vec<&str> = suffix.split([' ', '\t']).filter(|s| !s.is_empty()).collect();
    let state_field = *fields.first()?;
    if fields.len() < 20 || state_field.len() != 1 || !state_field.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let state = state_field.chars().next()?;
    let tty = *fields.get(4)?;
    let start = *fields.get(19)?;
    let tty_digits = tty.strip_prefix('-').unwrap_or(tty);
    let tty_ok = !tty_digits.is_empty() && tty_digits.bytes().all(|b| b.is_ascii_digit());
    if !tty_ok || start.is_empty() || !start.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((state, start.to_string()))
}

/// `/proc/<pid>/stat` 필드 22(시작 틱). 원본 `parseLinuxProcIdentity`와 같은 검증.
pub fn parse_proc_start_time(stat: &str) -> Option<String> {
    parse_proc_stat(stat).map(|(_, start)| start)
}

/// 원본 `isProcessIncarnation`: 정규 `linux:`/`darwin:`/`windows:` incarnation 문자열인지 확인한다.
pub fn is_process_incarnation(value: &str) -> bool {
    if let Some(rest) = value.strip_prefix("linux:") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = value.strip_prefix("darwin:") {
        let Some((secs, usecs)) = rest.split_once(':') else { return false };
        return !secs.is_empty() && !secs.starts_with('0') && secs.bytes().all(|b| b.is_ascii_digit()) && !usecs.is_empty() && usecs.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = value.strip_prefix("windows:") {
        if rest.is_empty() || (rest.len() > 1 && rest.starts_with('0')) || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        return rest.parse::<u64>().is_ok();
    }
    false
}

/// 읽기 전용 incarnation 관찰 결과(원본 `ProcessIncarnationObservation`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ProcessIncarnationObservation {
    Present(String),
    Absent,
    Unknown { reason_code: &'static str },
}

/// 원본 `observeProcessIncarnation`: 신호·종료·대기 없이 커널 프로세스 상태만 관찰한다.
pub fn observe_process_incarnation(pid: f64) -> ProcessIncarnationObservation {
    if !pid.is_finite() || pid <= 0.0 || pid.fract() != 0.0 || pid > i32::MAX as f64 {
        return ProcessIncarnationObservation::Unknown { reason_code: "invalid_pid" };
    }
    // SAFETY: 신호 0은 프로세스 존재 여부만 확인한다.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => ProcessIncarnationObservation::Absent,
            Some(libc::EPERM) => ProcessIncarnationObservation::Unknown { reason_code: "permission_denied" },
            _ => ProcessIncarnationObservation::Unknown { reason_code: "signal_probe_failed" },
        };
    }
    match std::fs::read_to_string(format!("/proc/{}/stat", pid as i64)) {
        Ok(stat) => match parse_proc_stat(&stat) {
            Some((_, start)) => ProcessIncarnationObservation::Present(format!("linux:{start}")),
            None => ProcessIncarnationObservation::Unknown { reason_code: "malformed_observation" },
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // kill(0) 직후 종료됐을 수 있으므로 한 번 더 ESRCH인지 확인한다.
            // SAFETY: 신호 0은 프로세스 존재 여부만 확인한다.
            let again = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if again != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                ProcessIncarnationObservation::Absent
            } else {
                ProcessIncarnationObservation::Unknown { reason_code: "proc_unavailable" }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => ProcessIncarnationObservation::Unknown { reason_code: "permission_denied" },
        Err(_) => ProcessIncarnationObservation::Unknown { reason_code: "proc_unavailable" },
    }
}

/// 원본 `ProcessObservation`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProcessObservation {
    Alive,
    Exited,
    Uncertain,
}

/// 원본 `observeProcess`: ESRCH, 일치하는 Linux 좀비(`Z`), 또는 바뀐 incarnation만이 종료 증거다.
pub fn observe_process(pid: f64, expected_incarnation: Option<&str>) -> ProcessObservation {
    observe_process_with(pid, expected_incarnation, process_incarnation)
}

/// 테스트에서 incarnation 읽기를 바꿀 수 있는 [`observe_process`].
pub fn observe_process_with(pid: f64, expected_incarnation: Option<&str>, read_incarnation: impl FnOnce(f64) -> Option<String>) -> ProcessObservation {
    if !pid.is_finite() || pid <= 0.0 || pid.fract() != 0.0 || pid > i32::MAX as f64 {
        return ProcessObservation::Uncertain;
    }
    // SAFETY: 신호 0은 프로세스 존재 여부만 확인한다.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => ProcessObservation::Exited,
            _ => ProcessObservation::Uncertain,
        };
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid as i64))
        && let Some((state, start)) = parse_proc_stat(&stat)
        && state == 'Z'
        && expected_incarnation == Some(format!("linux:{start}").as_str())
    {
        return ProcessObservation::Exited;
    }
    let Some(expected) = expected_incarnation else {
        return ProcessObservation::Uncertain;
    };
    let Some(actual) = read_incarnation(pid) else {
        return ProcessObservation::Uncertain;
    };
    if actual == expected { ProcessObservation::Alive } else { ProcessObservation::Exited }
}

/// 원본 `processIncarnation(pid)`: `linux:<시작 틱>`. 없거나 읽을 수 없으면 `None`.
pub fn process_incarnation(pid: f64) -> Option<String> {
    if !pid.is_finite() || pid <= 0.0 || pid.fract() != 0.0 || pid > i32::MAX as f64 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid as i64)).ok()?;
    parse_proc_start_time(&stat).map(|t| format!("linux:{t}"))
}

/// 원본 `processStartTime(pid)`: `ps -o lstart= -p <pid>`(LC_ALL=C, TZ=UTC). 실패는 `None`.
pub fn ps_start_time(pid: f64) -> Option<String> {
    if !pid.is_finite() || pid <= 0.0 {
        return None;
    }
    let out = Command::new("ps").args(["-o", "lstart=", "-p", &format!("{}", pid as i64)]).env("LC_ALL", "C").env("LANG", "C").env("TZ", "UTC").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 이 프로세스의 `ps` 시작 시각(원본 `currentProcessStartTime`: 실패하면 `"unknown"`).
pub fn own_start_time() -> &'static str {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE.get_or_init(|| ps_start_time(std::process::id() as f64).unwrap_or_else(|| "unknown".into()))
}

/// 이 프로세스의 incarnation(원본 `currentProcessIncarnation`).
pub fn own_incarnation() -> Option<&'static str> {
    static CACHE: OnceLock<Option<String>> = OnceLock::new();
    CACHE.get_or_init(|| process_incarnation(std::process::id() as f64)).as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_start_time_handles_parens_in_comm() {
        let stat = "123 (a (b) c) S 1 123 123 34816 123 4194304 100 0 0 0 1 1 0 0 20 0 1 0 258584310 1000 100 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        assert_eq!(parse_proc_start_time(stat).as_deref(), Some("258584310"));
        assert_eq!(parse_proc_start_time("0 (x) S 1"), None);
        assert_eq!(parse_proc_start_time("12 (x) S 1 2"), None);
    }

    #[test]
    fn own_process_is_alive_with_incarnation() {
        assert_eq!(owner_liveness(std::process::id() as f64), Liveness::Alive);
        assert!(own_incarnation().is_some_and(|i| i.starts_with("linux:")));
        assert_eq!(owner_liveness(0.0), Liveness::Unknown);
    }

    #[test]
    fn incarnation_validation_and_observation_match_upstream() {
        assert!(is_process_incarnation("linux:258584310"));
        assert!(is_process_incarnation("darwin:1700000000:42"));
        assert!(is_process_incarnation("windows:0"));
        assert!(is_process_incarnation("windows:18446744073709551615"));
        assert!(!is_process_incarnation("linux:"));
        assert!(!is_process_incarnation("darwin:0:42"));
        assert!(!is_process_incarnation("windows:01"));
        assert!(!is_process_incarnation("windows:18446744073709551616"));

        let me = std::process::id() as f64;
        let obs = observe_process_incarnation(me);
        assert!(matches!(obs, ProcessIncarnationObservation::Present(ref inc) if is_process_incarnation(inc)));
        assert_eq!(observe_process_incarnation(0.0), ProcessIncarnationObservation::Unknown { reason_code: "invalid_pid" });
        assert_eq!(observe_process_incarnation(-5.0), ProcessIncarnationObservation::Unknown { reason_code: "invalid_pid" });

        let expected = own_incarnation().unwrap();
        assert_eq!(observe_process(me, Some(expected)), ProcessObservation::Alive);
        assert_eq!(observe_process(me, Some("linux:0")), ProcessObservation::Exited);
        assert_eq!(observe_process(me, None), ProcessObservation::Uncertain);
        assert_eq!(observe_process_with(me, Some(expected), |_| None), ProcessObservation::Uncertain);

        let zombie_stat = "123 (child) Z 1 123 123 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 987654 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        assert_eq!(parse_proc_stat(zombie_stat), Some(('Z', "987654".into())));
    }
}

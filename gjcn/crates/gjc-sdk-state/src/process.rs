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

/// `/proc/<pid>/stat` 필드 22(시작 틱). 원본 `parseLinuxProcIdentity`와 같은 검증.
pub fn parse_proc_start_time(stat: &str) -> Option<String> {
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
    let pid_text = &record[..open];
    if pid_text.starts_with('0') || pid_text.is_empty() || !pid_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let suffix = &record[close + 1..];
    if !suffix.starts_with([' ', '\t']) {
        return None;
    }
    let fields: Vec<&str> = suffix.split([' ', '\t']).filter(|s| !s.is_empty()).collect();
    if fields.len() < 20 || fields[0].len() != 1 || !fields[0].bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let tty = fields[4];
    let start = fields[19];
    let tty_digits = tty.strip_prefix('-').unwrap_or(tty);
    let tty_ok = !tty_digits.is_empty() && tty_digits.bytes().all(|b| b.is_ascii_digit());
    if !tty_ok || start.is_empty() || !start.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(start.to_string())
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
}

//! 세션의 수명: tmux 창에서 gjc를 띄우고(새 세션·이어하기), 끝내고, 지난 세션을 나열한다.
//!
//! 원본 세션 호스트는 새 세션·이어하기·종료를 받지 않는다(`session.new`·`session.resume`·`session.close`는 `operation_prohibited`).
//! 그래서 이 add-on이 gjc 프로세스를 직접 띄우고 끝낸다. tmux 창에서 띄우므로 사용자는 터미널에서 같은 세션에 그대로 붙을 수 있다.

use crate::host::live_endpoints;
use gjc_sdk::Endpoint;
use gjc_session::{Paths, SessionInfo};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// gjc가 뜨고 endpoint 파일을 쓸 때까지 기다리는 시간.
const START_LIMIT: Duration = Duration::from_secs(45);
/// 종료 신호를 보낸 뒤 프로세스가 사라지기를 기다리는 시간.
const EXIT_LIMIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct Launcher {
    /// gjc를 띄우는 셸 명령(설정 `GJC_LAUNCH`, 기본 `gjc`).
    pub command: String,
    /// 창을 만들 tmux 세션 이름(설정 `GJC_TMUX_SESSION`, 기본 `gjc-discord`).
    pub tmux_session: String,
    /// 띄우는 세션의 시스템 프롬프트에 덧붙일 글(`--append-system-prompt`). 채팅 창으로 파일을 보내는 방법을 모델에게 알린다([`crate::outgoing::hint`]).
    pub append_prompt: Option<String>,
}

/// 셸 명령에 넣을 수 있게 작은따옴표로 싼다.
fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// 세션 id로 쓸 수 있는 글자만 있는지. 이 값은 셸 명령에 들어가므로 엄격히 본다.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn tmux(args: &[&str]) -> Result<String, String> {
    let out = Command::new("tmux").args(args).output().map_err(|e| format!("tmux를 실행하지 못했습니다: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("tmux {}: {}", args.first().copied().unwrap_or_default(), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

impl Launcher {
    /// gjc를 띄우는 셸 명령. `session_id`가 있으면 그 세션을 이어서 띄운다.
    fn command_line(&self, session_id: Option<&str>) -> String {
        let mut line = self.command.clone();
        if let Some(hint) = &self.append_prompt {
            line.push_str(&format!(" --append-system-prompt={}", shell_quoted(hint)));
        }
        if let Some(id) = session_id {
            line.push_str(&format!(" --resume={id}"));
        }
        line
    }

    /// tmux 창 하나에서 `command`를 띄운다. tmux 세션이 없으면 만든다.
    fn open_window(&self, cwd: &Path, name: &str, command: &str) -> Result<(), String> {
        let dir = cwd.to_string_lossy();
        let exists = Command::new("tmux").args(["has-session", "-t", &format!("={}", self.tmux_session)]).output().is_ok_and(|o| o.status.success());
        if exists {
            tmux(&["new-window", "-d", "-t", &format!("={}:", self.tmux_session), "-n", name, "-c", &dir, command]).map(|_| ())
        } else {
            tmux(&["new-session", "-d", "-s", &self.tmux_session, "-n", name, "-c", &dir, "-x", "200", "-y", "50", command]).map(|_| ())
        }
    }

    fn wait_for(&self, cwd: &Path, accept: impl Fn(&Endpoint) -> bool) -> Result<Endpoint, String> {
        let deadline = Instant::now() + START_LIMIT;
        while Instant::now() < deadline {
            if let Some(found) = live_endpoints(cwd).into_iter().find(|e| accept(e)) {
                return Ok(found);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err(format!("gjc가 {}초 안에 뜨지 않았습니다. tmux 세션 `{}`의 창을 확인하세요", START_LIMIT.as_secs(), self.tmux_session))
    }

    /// 새 세션을 띄우고 그 endpoint를 돌려준다.
    pub fn start_new(&self, cwd: &Path) -> Result<Endpoint, String> {
        let before: Vec<String> = live_endpoints(cwd).into_iter().map(|e| e.session_id).collect();
        self.open_window(cwd, "gjc", &self.command_line(None))?;
        self.wait_for(cwd, |e| !before.contains(&e.session_id))
    }

    /// 지난 세션을 이어서 띄우고 그 endpoint를 돌려준다. 이미 살아 있으면 그것을 돌려준다.
    pub fn resume(&self, cwd: &Path, session_id: &str) -> Result<Endpoint, String> {
        if !valid_session_id(session_id) {
            return Err("세션 id가 올바르지 않습니다".to_string());
        }
        if let Some(alive) = live_endpoints(cwd).into_iter().find(|e| e.session_id == session_id) {
            return Ok(alive);
        }
        self.open_window(cwd, "gjc", &self.command_line(Some(session_id)))?;
        self.wait_for(cwd, |e| e.session_id == session_id)
    }
}

/// 세션 호스트 프로세스에 종료 신호(SIGTERM)를 보내고 사라질 때까지 기다린다.
pub fn terminate(endpoint: &Endpoint) -> Result<(), String> {
    let status = Command::new("/bin/kill").args(["-TERM", &endpoint.pid.to_string()]).status().map_err(|e| format!("kill을 실행하지 못했습니다: {e}"))?;
    if !status.success() {
        return Err(format!("프로세스 {}에 신호를 보내지 못했습니다", endpoint.pid));
    }
    let deadline = Instant::now() + EXIT_LIMIT;
    while Instant::now() < deadline {
        if !endpoint.host_alive() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("프로세스 {}가 {}초 안에 끝나지 않았습니다", endpoint.pid, EXIT_LIMIT.as_secs()))
}

/// 터미널의 계획 검토 창에 있는 선택지 줄의 두 글(원본 TUI의 화면 글, 0.20.0). 화면의 한 줄에 둘 다 있으면 창이 떠 있다고 본다.
const REVIEW_MARKS: [&str; 2] = ["Approve and execute", "Refine plan"];
/// 검토 창을 닫으려 Esc를 누르는 횟수의 상한. 밀려 있던 승인 요청마다 창이 하나씩 다시 뜬다.
const ESCAPE_LIMIT: usize = 6;
/// Esc를 누른 뒤 화면이 바뀌기를 기다리는 시간.
const ESCAPE_SETTLE: Duration = Duration::from_millis(300);

/// `pid`의 부모 프로세스. `/proc/<pid>/stat`의 넷째 칸이다(둘째 칸의 이름에 공백·괄호가 있을 수 있어 마지막 `)` 뒤에서 센다).
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// `tmux list-panes -a -F '#{pane_pid} #{pane_id}'`의 출력에서, 첫 프로세스가 `pids` 가운데 하나인 창의 id.
fn pane_in(listed: &str, pids: &[u32]) -> Option<String> {
    let panes: Vec<(u32, &str)> = listed.lines().filter_map(|line| line.split_once(' ')).filter_map(|(pid, id)| Some((pid.parse().ok()?, id))).collect();
    pids.iter().find_map(|pid| panes.iter().find(|(pane_pid, _)| pane_pid == pid).map(|(_, id)| id.to_string()))
}

/// 화면 글에 계획 검토 창이 떠 있는지.
fn review_shown(screen: &str) -> bool {
    screen.lines().any(|line| REVIEW_MARKS.iter().all(|mark| line.contains(mark)))
}

/// 세션의 터미널(tmux 창)에 떠 있는 계획 검토 창을 Esc로 닫는다. 닫았으면 `Ok(true)`, 떠 있지 않았으면 `Ok(false)`.
///
/// 원본에는 그 창을 닫는 호스트 조작이 없고, 창이 떠 있는 동안에는 다음 계획이 승인을 구하지 못한다
/// (실측 `appclone/bench/host-plan-original.txt`). 그래서 화면을 보고 창이 떠 있을 때만 Esc를 누른다.
///
/// - 창의 첫 프로세스가 gjc이거나 gjc를 바로 띄운 프로세스일 때만 한다. 더 먼 조상의 창(이 프로그램을 돌리는 터미널 등)은 건드리지 않는다.
/// - `idle`이 거짓이면(세션이 턴을 돌리고 있다) 누르지 않는다. 턴 도중의 Esc는 그 턴을 끊는다.
/// - `appear` 동안 창이 뜨기를 기다린다(원본은 턴을 끊은 뒤에 창을 띄운다).
pub fn dismiss_review(endpoint: &Endpoint, appear: Duration, idle: impl Fn() -> bool) -> Result<bool, String> {
    let near: Vec<u32> = [Some(endpoint.pid), parent_of(endpoint.pid)].into_iter().flatten().collect();
    let pane = pane_in(&tmux(&["list-panes", "-a", "-F", "#{pane_pid} #{pane_id}"])?, &near).ok_or("이 세션이 도는 tmux 창을 찾지 못했습니다")?;
    let shown = || tmux(&["capture-pane", "-p", "-t", &pane]).map(|screen| review_shown(&screen));
    let deadline = Instant::now() + appear;
    let mut pressed = 0;
    loop {
        if shown()? {
            if pressed >= ESCAPE_LIMIT {
                return Err(format!("Esc를 {pressed}번 눌렀지만 검토 창이 닫히지 않습니다"));
            }
            if !idle() {
                return Err("세션이 다시 돌고 있어 검토 창을 닫지 않았습니다".to_string());
            }
            tmux(&["send-keys", "-t", &pane, "Escape"])?;
            pressed += 1;
        } else if pressed > 0 {
            // 밀려 있던 승인 요청이 있으면 창이 곧 다시 뜬다. 한 번 더 보고 끝낸다.
            std::thread::sleep(ESCAPE_SETTLE);
            if !shown()? {
                return Ok(true);
            }
            continue;
        } else if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(ESCAPE_SETTLE);
    }
}

/// 고를 수 있는 지난 세션 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Past {
    pub id: String,
    /// 제목, 없으면 첫 사용자 글의 앞부분.
    pub label: String,
    /// 마지막으로 고친 시각(`MM-DD HH:MM`, 이 장비의 시간대).
    pub when: String,
}

/// 세션 파일 앞부분에서 첫 사용자 글을 찾는다(앞 200줄까지만 본다).
fn first_user_text(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    for line in BufReader::new(file).lines().take(200) {
        let Ok(entry) = serde_json::from_str::<Value>(&line.ok()?) else { continue };
        let Some(message) = entry.get("message").filter(|m| m.get("role").and_then(Value::as_str) == Some("user")) else { continue };
        let text = match message.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" "),
            _ => continue,
        };
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    None
}

fn describe(info: &SessionInfo) -> Past {
    let label = info.title.clone().filter(|t| !t.trim().is_empty()).or_else(|| first_user_text(&info.path)).unwrap_or_else(|| "(내용 없음)".to_string());
    let when = jiff::Timestamp::try_from(info.modified).map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime("%m-%d %H:%M").to_string()).unwrap_or_default();
    Past { id: info.id.clone(), label: crate::text::preview(&label, 70), when }
}

/// `cwd`의 지난 세션을 최근 것부터 `limit`개.
pub fn past_sessions(paths: &Paths, cwd: &Path, limit: usize) -> Vec<Past> {
    gjc_session::session::list(paths, cwd).iter().filter(|s| valid_session_id(&s.id)).take(limit).map(describe).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 세션이_도는_창과_검토_창을_알아본다() {
        let listed = "100 %0\n250 %7\n300 %12\n";
        assert_eq!(pane_in(listed, &[250, 249]), Some("%7".to_string()));
        assert_eq!(pane_in(listed, &[999, 300]), Some("%12".to_string()), "gjc를 바로 띄운 프로세스의 창");
        assert_eq!(pane_in(listed, &[25]), None, "pid의 일부만 맞는 것은 아니다");
        assert_eq!(pane_in("", &[100]), None);
        assert_eq!(parent_of(std::process::id()), Some(std::os::unix::process::parent_id()));

        // 실측한 화면(`appclone/bench/host-plan-original.txt`).
        let screen = " Plan review\n 1 │ # 탐침 계획\n   Approve and execute    Approve and compact context    Approve and keep context    Refine plan\n 1-5/5  s:source line";
        assert!(review_shown(screen));
        assert!(!review_shown(" 받은 글: Approve and execute\n Refine plan 이라는 글이 다른 줄에 있다"), "대화에 그 글이 따로 나온 것은 창이 아니다");
        assert!(!review_shown(" > Type your message..."));
    }

    #[test]
    fn 띄우는_명령에_안내와_이어할_세션을_붙인다() {
        let plain = Launcher { command: "gjc --model m".into(), tmux_session: "t".into(), append_prompt: None };
        assert_eq!(plain.command_line(None), "gjc --model m");
        assert_eq!(plain.command_line(Some("01a1")), "gjc --model m --resume=01a1");
        let hinted = Launcher { append_prompt: Some("it's ![a](b) $HOME".into()), ..plain };
        assert_eq!(hinted.command_line(Some("01a1")), "gjc --model m --append-system-prompt='it'\\''s ![a](b) $HOME' --resume=01a1");
        // 셸이 실제로 한 인자로 읽는지 본다.
        let out = Command::new("sh").args(["-c", &hinted.command_line(None).replacen("gjc --model m", "printf '%s\\n'", 1)]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "--append-system-prompt=it's ![a](b) $HOME\n");
    }

    #[test]
    fn 세션_id는_16진수와_붙임표만_받는다() {
        assert!(valid_session_id("01a1c81d-88a4-755f-94c4-a67a2e605548"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("abc; rm -rf /"));
        assert!(!valid_session_id("$(id)"));
        assert!(!valid_session_id(&"a".repeat(65)));
    }

    #[test]
    fn 제목이_없으면_첫_사용자_글을_쓴다() {
        let dir = std::env::temp_dir().join(format!("gjc-discord-past-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":5,"id":"01a1","cwd":"/w"}"#,
                "\n",
                r#"{"type":"model_change","model":"m"}"#,
                "\n깨진 줄\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"답"}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"로그인 버그를\n고쳐 줘"}]}}"#,
                "\n"
            ),
        )
        .unwrap();
        assert_eq!(first_user_text(&path).as_deref(), Some("로그인 버그를\n고쳐 줘"));
        let info = SessionInfo { path: path.clone(), id: "01a1".into(), cwd: None, title: None, timestamp: None, modified: std::time::SystemTime::UNIX_EPOCH, size: 0 };
        assert_eq!(describe(&info).label, "로그인 버그를 고쳐 줘");
        let titled = SessionInfo { title: Some("인증 정리".into()), ..info };
        assert_eq!(describe(&titled).label, "인증 정리");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! 명령줄 인자와 설정 파일. 비밀값(봇 토큰)은 환경 변수나 설정 파일로만 받고 명령줄 인자로는 받지 않는다.

use crate::engine::Feed;
use crate::launch::Launcher;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub cwd: PathBuf,
    pub session: Option<String>,
    pub env_file: Option<PathBuf>,
    pub all_turns: bool,
    pub feed: Feed,
}

/// 답을 얻는 방식의 기본값. 스트림을 받는 연결이 둘 붙으면 글 조각이 초당 1000개 올 때 TUI의 최대 출력 공백이
/// 1.6~2.4초에서 4.3~4.8초로 늘었고, 스트림 없이 붙은 연결 둘은 연결이 없을 때와 같았다(`appclone/bench/MEASUREMENT.md`).
pub const FEED_DEFAULT: Feed = Feed::Ring;
/// 긴 턴의 진행 카드를 올리고 고치는 기본 간격(초).
pub const PROGRESS_DEFAULT_SECS: u64 = 60;

/// 공통 인자 설명. 전송 계층이 자기 사용법 글에 붙인다.
pub const ARGS_HELP: &str = "  --cwd DIR      gjc 세션이 도는 작업 폴더(기본: 현재 폴더). 채팅에서 /cd로 옮겼으면 옮긴 폴더에서 이어 간다\n  --session ID   붙을 세션 id(기본: 그 폴더에서 살아 있는 세션이 하나면 그것)\n  --env FILE     설정 파일\n  --all-turns    터미널에서 시작한 턴의 답과 질문도 채팅으로 보낸다(기본: 채팅으로 시작한 턴만)\n  --feed KIND    답을 얻는 방식. ring(기본): 턴이 끝나면 그 턴의 결과를 조회한다. TUI에 부담을 주지 않는다\n                 stream: 세션 스트림을 받는다. 도구 실행과 중간 글이 로그에 남지만, 글이 빨리 나올 때 TUI가 느려진다\n\n로그는 표준 오류로 나간다.\n\n공통 설정 키: GJC_LAUNCH (새 세션을 띄울 명령, 기본 gjc), GJC_TMUX_SESSION (창을 만들 tmux 세션)";

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options { cwd: PathBuf::from("."), session: None, env_file: None, all_turns: false, feed: FEED_DEFAULT };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name}에 값이 필요합니다"));
        match arg.as_str() {
            "--cwd" => options.cwd = PathBuf::from(value("--cwd")?),
            "--session" => options.session = Some(value("--session")?),
            "--env" => options.env_file = Some(PathBuf::from(value("--env")?)),
            "--all-turns" => options.all_turns = true,
            "--feed" => {
                options.feed = match value("--feed")?.as_str() {
                    "ring" => Feed::Ring,
                    "stream" => Feed::Stream,
                    other => return Err(format!("--feed는 ring 또는 stream입니다: {other}")),
                }
            }
            other => return Err(format!("모르는 인자: {other}")),
        }
    }
    Ok(options)
}

/// `KEY=VALUE` 줄을 읽는다. 빈 줄과 `#` 줄은 건너뛰고, 값을 감싼 따옴표는 벗긴다.
pub fn parse_env(content: &str) -> HashMap<String, String> {
    content
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))).unwrap_or(value);
            Some((key.trim().to_string(), value.to_string()))
        })
        .collect()
}

/// 설정 값 조회: 환경 변수가 설정 파일보다 앞선다. 빈 값은 없는 것으로 본다.
pub struct Settings {
    from_file: HashMap<String, String>,
}

impl Settings {
    /// `env_file`을 주면 그 파일(없으면 오류), 아니면 `~/.config/<default_dir>/env`(없어도 된다)를 읽는다.
    pub fn load(env_file: Option<&Path>, default_dir: &str) -> Result<Settings, String> {
        let path = match env_file {
            Some(p) => Some(p.to_path_buf()),
            None => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join(default_dir).join("env")),
        };
        let from_file = match &path {
            Some(p) => match std::fs::read_to_string(p) {
                Ok(content) => parse_env(&content),
                Err(e) if env_file.is_some() => return Err(format!("{}: {e}", p.display())),
                Err(_) => HashMap::new(),
            },
            None => HashMap::new(),
        };
        Ok(Settings { from_file })
    }

    pub fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok().filter(|v| !v.is_empty()).or_else(|| self.from_file.get(key).cloned()).filter(|v| !v.is_empty())
    }

    pub fn required(&self, key: &str) -> Result<String, String> {
        self.get(key).ok_or_else(|| format!("{key}가 설정되지 않았습니다"))
    }

    /// 긴 턴의 진행 카드를 올리고 고치는 간격(`GJC_PROGRESS_SECS`, 초). 없으면 [`PROGRESS_DEFAULT_SECS`]초, `0`이면 올리지 않는다.
    pub fn progress_every(&self) -> Result<Option<Duration>, String> {
        match self.get("GJC_PROGRESS_SECS") {
            None => Ok(Some(Duration::from_secs(PROGRESS_DEFAULT_SECS))),
            Some(text) => match text.trim().parse::<u64>() {
                Ok(0) => Ok(None),
                Ok(secs) => Ok(Some(Duration::from_secs(secs))),
                Err(_) => Err(format!("GJC_PROGRESS_SECS는 0 이상의 정수(초)입니다: {text}")),
            },
        }
    }

    /// gjc를 띄우는 방법. `default_tmux`는 `GJC_TMUX_SESSION`이 없을 때 쓸 tmux 세션 이름이다.
    pub fn launcher(&self, default_tmux: &str, append_prompt: String) -> Launcher {
        Launcher { command: self.get("GJC_LAUNCH").unwrap_or_else(|| "gjc".to_string()), tmux_session: self.get("GJC_TMUX_SESSION").unwrap_or_else(|| default_tmux.to_string()), append_prompt: Some(append_prompt) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 설정_파일은_주석과_따옴표를_다룬다() {
        let env = parse_env("# 주석\nDISCORD_BOT_TOKEN=\"abc.def\"\nexport DISCORD_USER_ID='42'\n\nX = y z \n줄\n");
        assert_eq!(env.get("DISCORD_BOT_TOKEN").map(String::as_str), Some("abc.def"));
        assert_eq!(env.get("DISCORD_USER_ID").map(String::as_str), Some("42"));
        assert_eq!(env.get("X").map(String::as_str), Some("y z"));
        assert_eq!(env.len(), 3);
    }

    #[test]
    fn 인자는_값이_빠지거나_모르면_거절한다() {
        let ok = parse_args(&["--cwd".into(), "/w".into(), "--session".into(), "s1".into()]).unwrap();
        assert_eq!(ok, Options { cwd: PathBuf::from("/w"), session: Some("s1".into()), env_file: None, all_turns: false, feed: Feed::Ring });
        assert!(parse_args(&["--all-turns".into()]).unwrap().all_turns);
        assert_eq!(parse_args(&[]).unwrap().feed, Feed::Ring, "기본은 스트림을 받지 않는다");
        assert_eq!(parse_args(&["--feed".into(), "stream".into()]).unwrap().feed, Feed::Stream);
        assert!(parse_args(&["--feed".into(), "빠르게".into()]).is_err());
        assert!(parse_args(&["--feed".into()]).is_err());
        assert_eq!(parse_args(&["--cwd".into()]).err(), Some("--cwd에 값이 필요합니다".into()));
        assert_eq!(parse_args(&["--token".into(), "x".into()]).err(), Some("모르는 인자: --token".into()));
    }

    #[test]
    fn 진행_카드_간격은_초로_정하고_0이면_끈다() {
        let with = |value: &str| Settings { from_file: HashMap::from([("GJC_PROGRESS_SECS".to_string(), value.to_string())]) }.progress_every();
        assert_eq!(with("5"), Ok(Some(Duration::from_secs(5))));
        assert_eq!(with(" 300 "), Ok(Some(Duration::from_secs(300))));
        assert_eq!(with("0"), Ok(None));
        assert_eq!(with("빨리"), Err("GJC_PROGRESS_SECS는 0 이상의 정수(초)입니다: 빨리".into()));
        assert_eq!(with("-1"), Err("GJC_PROGRESS_SECS는 0 이상의 정수(초)입니다: -1".into()));
    }

    #[test]
    fn 지정한_설정_파일이_없으면_오류다() {
        assert!(Settings::load(Some(Path::new("/nonexistent/gjc-bridge-env")), "x").is_err());
        let dir = std::env::temp_dir().join(format!("gjc-bridge-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("env");
        std::fs::write(&file, "GJC_BRIDGE_TEST_ONLY_KEY=파일값\nGJC_LAUNCH=my-gjc --flag\n").unwrap();
        let settings = Settings::load(Some(&file), "x").unwrap();
        assert_eq!(settings.get("GJC_BRIDGE_TEST_ONLY_KEY").as_deref(), Some("파일값"));
        assert_eq!(settings.required("GJC_BRIDGE_TEST_MISSING").err(), Some("GJC_BRIDGE_TEST_MISSING가 설정되지 않았습니다".into()));
        assert_eq!(settings.progress_every(), Ok(Some(Duration::from_secs(60))), "따로 정하지 않으면 1분마다");
        let launcher = settings.launcher("기본세션", "안내".into());
        assert_eq!((launcher.command.as_str(), launcher.tmux_session.as_str(), launcher.append_prompt.as_deref()), ("my-gjc --flag", "기본세션", Some("안내")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

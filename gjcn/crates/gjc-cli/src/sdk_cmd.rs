//! `gjcn sdk broker-internal --agent-dir <d>`(분리 기동)와 `gjcn sdk broker run [--agent-dir <d>]`(전경 감독자용).
//! 원본 `commands/sdk.ts`(1644-1650 argv 문법, 1697-1731 `broker run`)와 `isSafeSdkInternalAgentDir`를 옮겼다.
//! 그 밖의 `sdk` 하위 명령은 여기서 가로채지 않는다(`None`): 기존 동작 그대로다.

use std::path::{Path, PathBuf};

/// 원본 `isSafeSdkInternalAgentDir`: 절대 경로, `-`로 시작하지 않음, 제어 문자 없음, 4096자 이하.
fn is_safe_agent_dir(path: &str) -> bool {
    !path.is_empty() && path.len() <= 4096 && Path::new(path).is_absolute() && !path.starts_with('-') && !path.chars().any(|c| c.is_control())
}

/// 원본 공개 명령 실패(`kind: "usage"`)의 stderr 렌더링과 종료 코드 2.
fn usage_failure(command: &[&str]) -> u8 {
    let command_json = serde_json::to_string(command).unwrap_or_default();
    let mut help: Vec<&str> = if command.len() == 1 { vec!["sdk"] } else { command.to_vec() };
    help.push("--help");
    let error = serde_json::json!({
        "code": "usage",
        "category": "usage",
        "message": "The command arguments are invalid.",
        "retryability": "no",
        "outcomeCertainty": "not-applied",
        "references": [],
        "nextSteps": [{
            "description": "Read the exact command help and correct the input.",
            "disruption": "none",
            "requiresConfirmation": false,
            "executable": "gjc",
            "argv": help,
        }],
    });
    eprintln!("COMMAND {command_json}\nERROR {error}\nCOMPLETE true\nEVIDENCE {{\"status\":\"inline\"}}\nOMITTED_OPTIONAL []\nCONTINUATION null");
    2
}

/// `broker run`의 `--agent-dir` 값: `--agent-dir V` 또는 `--agent-dir=V`, 중복이면 마지막. 다른 토큰은 사용법 오류.
fn parse_run_flags(rest: &[String]) -> Result<Option<String>, ()> {
    let mut value = None;
    let mut i = 0;
    while i < rest.len() {
        if let Some(v) = rest[i].strip_prefix("--agent-dir=") {
            value = Some(v.to_string());
        } else if rest[i] == "--agent-dir" {
            i += 1;
            value = Some(rest.get(i).ok_or(())?.clone());
        } else {
            return Err(());
        }
        i += 1;
    }
    Ok(value)
}

/// 원본 `path.resolve(flag ?? getAgentDir())`.
pub(crate) fn resolve_agent_dir(flag: Option<String>) -> Option<PathBuf> {
    let base = match flag {
        Some(v) => PathBuf::from(v),
        None => gjc_session::paths::Paths::from_env().ok()?.agent_dir().to_path_buf(),
    };
    std::path::absolute(base).ok()
}

/// `sdk broker-internal`·`sdk broker run`·`sdk session …`·`sdk spawn …`이면 끝까지 실행해 종료 코드를 돌려준다. 아니면 `None`.
pub fn run(argv: &[String]) -> Option<u8> {
    if argv.first().map(String::as_str) != Some("sdk") {
        return None;
    }
    // `sdk session …`(list·inspect·status·send·raw …)는 세션 CLI가 맡는다.
    if argv.get(1).map(String::as_str) == Some("session") {
        return crate::sdk_session::run(argv);
    }
    // `sdk spawn …`는 마스터 세션의 spawn CLI다(원본 `commands/sdk.ts`의 `operation === "spawn"` 갈래).
    if argv.get(1).map(String::as_str) == Some("spawn") {
        return crate::sdk_spawn::run(&argv[2..]);
    }
    let (public_run, rest) = match (argv.get(1).map(String::as_str), argv.get(2).map(String::as_str)) {
        (Some("broker-internal"), _) => (false, &argv[2..]),
        (Some("broker"), Some("run")) => (true, &argv[3..]),
        _ => return None,
    };
    // 도움말 요청은 기존 경로에 맡긴다.
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        return None;
    }
    let command: &[&str] = if public_run { &["sdk", "broker", "run"] } else { &["sdk"] };
    let agent_dir = if public_run {
        let Ok(flag) = parse_run_flags(rest) else { return Some(usage_failure(command)) };
        resolve_agent_dir(flag)
    } else {
        // 분리 기동의 argv는 정확히 `--agent-dir <절대 안전 경로>` 하나다.
        match rest {
            [flag, dir] if flag == "--agent-dir" && is_safe_agent_dir(dir) => Some(PathBuf::from(dir)),
            _ => None,
        }
    };
    let Some(agent_dir) = agent_dir.filter(|d| is_safe_agent_dir(&d.to_string_lossy())) else { return Some(usage_failure(command)) };
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("gjcn sdk: cannot start the async runtime: {e}");
            return Some(1);
        }
    };
    let code = runtime.block_on(gjc_broker::run::run_broker(agent_dir, public_run));
    // 남은 감시 스레드·소켓을 기다리지 않고 바로 나간다(종료 기록과 정리는 끝났다).
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_agent_dir_grammar() {
        assert!(is_safe_agent_dir("/tmp/a"));
        assert!(!is_safe_agent_dir("rel"));
        assert!(!is_safe_agent_dir("-/x"));
        assert!(!is_safe_agent_dir("/tmp/a\nb"));
        assert!(!is_safe_agent_dir(&format!("/{}", "a".repeat(4096))));
    }

    #[test]
    fn run_flags_follow_the_original_grammar() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_run_flags(&v(&[])), Ok(None));
        assert_eq!(parse_run_flags(&v(&["--agent-dir", "/a", "--agent-dir=/b"])), Ok(Some("/b".into())));
        assert!(parse_run_flags(&v(&["--agent-dir"])).is_err());
        assert!(parse_run_flags(&v(&["extra"])).is_err());
    }
}

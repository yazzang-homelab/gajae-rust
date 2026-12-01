//! gjc 세션 CLI의 raw 해치(`gjc sdk session raw control|query <sessionId> … --json`)(원본 `bridge/src/sdk-cli.ts:1-72`).
//!
//! ACP가 거절하는 세션 SDK 작업(외부 권한 승인 채널 `permission.channel.set`, `permission.requests.list`,
//! `permission.respond`)에 닿는 공식 경로다. 호출마다 gjc 프로세스를 띄운다(pve3에서 2.2~3.8초).
//!
//! 원본과 일부러 다른 점:
//! - 실행 자체가 실패하면(명령 없음 등) 원본 `Bun.spawn`은 일반 `Error`를 던진다. 여기서는 `SdkCliError`(코드 `cli_failed`)로
//!   돌려준다. hub는 `error.message`만 로그에 쓰므로(`hub.ts:713`) 관측되는 차이는 없다.
//! - 시간 초과로 죽은 프로세스의 종료 코드는 `status.code()`가 없으면 `128 + 신호`로 적는다(Bun이 주는 값은 확인하지 못했다).
//! - 응답에 `result`가 없는 `ok: true`는 JS `undefined` 대신 `Value::Null`을 돌려준다.
//!
//! 미구현: 없음.
//!
//! hub 사용 규칙: `SdkCliError`는 일반 예외다. 앱에 올릴 때는 `RpcError::plain(error.message)`로 바꾼다(`hub.ts`는 원본에서
//! `error instanceof Error ? error.message : String(error)`만 쓴다).

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// 제한 시간 기본값(ms)(`sdk-cli.ts:27`).
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;

/// 실패 문구에 싣는 stderr의 최대 UTF-16 단위 수(`sdk-cli.ts:56`).
const STDERR_LIMIT: usize = 300;

/// SDK CLI 설정(`sdk-cli.ts:9-15`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkCliOptions {
    /// `--mode=acp`가 없는 gjc 실행 명령(`tmux::tui_command` 참고).
    pub command: Vec<String>,
    /// gjc 에이전트 디렉터리. CLI가 브리지의 ACP 프로세스와 같은 브로커로 세션을 찾게 한다.
    pub agent_dir: String,
    /// 제한 시간(ms). 없으면 [`DEFAULT_TIMEOUT_MS`].
    pub timeout_ms: Option<u64>,
}

/// 원본 `SdkCliError`(`sdk-cli.ts:17-24`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkCliError {
    /// 실패 코드. gjc가 준 코드이거나 `cli_failed`.
    pub code: String,
    /// 오류 문구.
    pub message: String,
}

impl SdkCliError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> SdkCliError {
        SdkCliError { code: code.into(), message: message.into() }
    }
}

impl std::fmt::Display for SdkCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SdkCliError {}

/// `control` 하위 명령 인자(`sdk-cli.ts:36`). `input`은 JSON 문자열로 넘어간다.
pub fn control_args(session_id: &str, operation: &str, input: &Value) -> Vec<String> {
    vec![
        "control".to_string(),
        session_id.to_string(),
        "--op".to_string(),
        operation.to_string(),
        "--json-input".to_string(),
        input.to_string(),
    ]
}

/// `query` 하위 명령 인자(`sdk-cli.ts:40`).
pub fn query_args(session_id: &str, query: &str) -> Vec<String> {
    vec!["query".to_string(), session_id.to_string(), "--query".to_string(), query.to_string()]
}

/// 실행할 전체 명령줄: `command… sdk session raw <args…> --json`(`sdk-cli.ts:44`).
pub fn full_argv(command: &[String], args: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = command.to_vec();
    argv.extend(["sdk", "session", "raw"].map(String::from));
    argv.extend(args.iter().cloned());
    argv.push("--json".to_string());
    argv
}

/// 앞에서 UTF-16 단위로 `limit`개만 남긴 문자열(JS `slice(0, limit)`). 서로게이트 쌍이 잘리면 반쪽은 `U+FFFD`가 된다.
fn slice_utf16(text: &str, limit: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(limit).collect();
    String::from_utf16_lossy(&units)
}

/// CLI의 stdout·stderr·종료 코드를 해석한다(`sdk-cli.ts:53-70`).
///
/// - stdout이 JSON이 아니면 `cli_failed`와 `gjc sdk session raw exited <code> (<N> bytes of stdout): <stderr 앞 300자>`.
///   `N`은 JS `stdout.length`(UTF-16 단위 수)다. stdout에 요청의 명령이나 파일 내용이 실릴 수 있어 크기만 적는다.
/// - `ok === true`면 `result`(없으면 `Null`).
/// - 아니면 `error`(없거나 null이면 응답 자체: CLI 실패는 `gjc.command-error` 봉투)의 문자열 `code`·`message`를 오류로.
///   없으면 `cli_failed`와 `gjc sdk session raw exited <code>`.
pub fn parse_response(stdout: &str, stderr: &str, code: i32) -> Result<Value, SdkCliError> {
    let response: Value = match serde_json::from_str(stdout.trim()) {
        Ok(value) => value,
        Err(_) => {
            return Err(SdkCliError::new(
                "cli_failed",
                format!(
                    "gjc sdk session raw exited {code} ({} bytes of stdout): {}",
                    stdout.encode_utf16().count(),
                    slice_utf16(stderr.trim(), STDERR_LIMIT)
                ),
            ));
        }
    };
    if response.get("ok") == Some(&Value::Bool(true)) {
        return Ok(response.get("result").cloned().unwrap_or(Value::Null));
    }
    let error = match response.get("error") {
        Some(inner) if !inner.is_null() => inner,
        _ => &response,
    };
    let err_code = error.get("code").and_then(Value::as_str).unwrap_or("cli_failed");
    let message = match error.get("message").and_then(Value::as_str) {
        Some(message) => message.to_string(),
        None => format!("gjc sdk session raw exited {code}"),
    };
    Err(SdkCliError::new(err_code, message))
}

/// 파이프를 끝까지 읽는다. 읽기 오류는 거기까지 읽은 것으로 친다(JS `Response.text()`는 닫힌 스트림에서 읽은 만큼을 준다).
async fn read_all<R: AsyncRead + Unpin>(pipe: Option<R>) -> String {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf).await;
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// gjc CLI를 자식으로 띄워 세션의 SDK 작업을 부른다(`sdk-cli.ts:26-72`).
pub struct SdkCli {
    options: SdkCliOptions,
}

impl SdkCli {
    /// 설정으로 만든다.
    pub fn new(options: SdkCliOptions) -> SdkCli {
        SdkCli { options }
    }

    /// `gjc sdk session raw control <id> --op <op> --json-input <input> --json`(`sdk-cli.ts:35-37`).
    pub async fn control(&self, session_id: &str, cwd: &str, operation: &str, input: &Value) -> Result<Value, SdkCliError> {
        self.run(cwd, &control_args(session_id, operation, input)).await
    }

    /// `gjc sdk session raw query <id> --query <query> --json`(`sdk-cli.ts:39-41`).
    pub async fn query(&self, session_id: &str, cwd: &str, query: &str) -> Result<Value, SdkCliError> {
        self.run(cwd, &query_args(session_id, query)).await
    }

    /// 한 번 실행한다. `cwd`에서, `GJC_CODING_AGENT_DIR`만 덮어쓴 부모 환경으로, 제한 시간이 지나면 죽인다(`sdk-cli.ts:43-71`).
    async fn run(&self, cwd: &str, args: &[String]) -> Result<Value, SdkCliError> {
        let argv = full_argv(&self.options.command, args);
        let Some((program, rest)) = argv.split_first() else {
            return Err(SdkCliError::new("cli_failed", "gjc 실행 명령이 비어 있습니다"));
        };
        let mut child = Command::new(program)
            .args(rest)
            .current_dir(cwd)
            .env("GJC_CODING_AGENT_DIR", &self.options.agent_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| SdkCliError::new("cli_failed", error.to_string()))?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let timeout = Duration::from_millis(self.options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
        let mut reads = Box::pin(async move { tokio::join!(read_all(stdout_pipe), read_all(stderr_pipe)) });
        let (stdout, stderr) = match tokio::time::timeout(timeout, &mut reads).await {
            Ok(done) => done,
            Err(_) => {
                // 제한 시간: 프로세스를 죽이면 파이프가 닫혀 읽기가 끝난다(원본의 `proc.kill()`).
                let _ = child.start_kill();
                (&mut reads).await
            }
        };
        let code = match child.wait().await {
            Ok(status) => exit_code(&status),
            Err(_) => -1,
        };
        parse_response(&stdout, &stderr, code)
    }
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match status.code() {
        Some(code) => code,
        None => status.signal().map_or(-1, |signal| 128 + signal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn control_인자는_입력을_json_문자열로_넘긴다() {
        let args = control_args("abc", "permission.respond", &json!({"sessionId": "abc", "id": "r1", "optionId": "allow_once"}));
        assert_eq!(
            args,
            v(&["control", "abc", "--op", "permission.respond", "--json-input", r#"{"sessionId":"abc","id":"r1","optionId":"allow_once"}"#])
        );
    }

    #[test]
    fn query_인자와_전체_명령줄은_sdk_session_raw와_json을_끼운다() {
        assert_eq!(query_args("abc", "permission.requests.list"), v(&["query", "abc", "--query", "permission.requests.list"]));
        assert_eq!(
            full_argv(&v(&["/bin/gjc", "--model", "x"]), &query_args("abc", "q")),
            v(&["/bin/gjc", "--model", "x", "sdk", "session", "raw", "query", "abc", "--query", "q", "--json"])
        );
    }

    #[test]
    fn 정상_응답은_result를_돌려준다() {
        let out = "  {\"ok\":true,\"result\":{\"enabled\":true,\"n\":[1,2]}}\n";
        assert_eq!(parse_response(out, "", 0).unwrap(), json!({"enabled": true, "n": [1, 2]}));
        // result가 없으면 Null.
        assert_eq!(parse_response(r#"{"ok":true}"#, "", 0).unwrap(), Value::Null);
    }

    #[test]
    fn 실패한_작업은_error의_코드와_문구를_쓴다() {
        let error = parse_response(r#"{"ok":false,"error":{"code":"prohibited","message":"permission.channel.set is prohibited for ACP."}}"#, "", 1).unwrap_err();
        assert_eq!(error, SdkCliError { code: "prohibited".into(), message: "permission.channel.set is prohibited for ACP.".into() });
    }

    #[test]
    fn cli_실패_봉투는_응답_자체의_코드와_문구를_쓴다() {
        let error = parse_response(r#"{"type":"gjc.command-error","code":"no_session","message":"세션이 없습니다"}"#, "", 2).unwrap_err();
        assert_eq!(error, SdkCliError { code: "no_session".into(), message: "세션이 없습니다".into() });
        // error가 null이어도 응답 자체로 돌아간다.
        let error = parse_response(r#"{"ok":false,"error":null,"code":"x","message":"y"}"#, "", 2).unwrap_err();
        assert_eq!(error, SdkCliError { code: "x".into(), message: "y".into() });
    }

    #[test]
    fn 코드나_문구가_문자열이_아니면_기본값을_쓴다() {
        let error = parse_response(r#"{"ok":false,"error":{"code":5,"message":null}}"#, "", 3).unwrap_err();
        assert_eq!(error, SdkCliError { code: "cli_failed".into(), message: "gjc sdk session raw exited 3".into() });
        // JSON이지만 객체가 아닌 응답.
        for text in ["null", "7", "\"x\"", "[1]"] {
            let error = parse_response(text, "", 9).unwrap_err();
            assert_eq!(error, SdkCliError { code: "cli_failed".into(), message: "gjc sdk session raw exited 9".into() });
        }
        // ok가 true가 아닌 값(문자열 "true")은 성공이 아니다.
        assert!(parse_response(r#"{"ok":"true","result":1}"#, "", 0).is_err());
    }

    #[test]
    fn 깨진_출력은_크기와_stderr_앞부분만_담아_cli_failed로_돌린다() {
        let error = parse_response("not json 가나", "  boom: 원인\n", 1).unwrap_err();
        // "not json 가나"는 UTF-16 단위로 11개.
        assert_eq!(error.code, "cli_failed");
        assert_eq!(error.message, "gjc sdk session raw exited 1 (11 bytes of stdout): boom: 원인");
        // 빈 출력.
        let error = parse_response("", "", 4).unwrap_err();
        assert_eq!(error.message, "gjc sdk session raw exited 4 (0 bytes of stdout): ");
    }

    #[test]
    fn stderr는_utf16_단위_300개까지만_싣는다() {
        let long = "가".repeat(400);
        let error = parse_response("x", &long, 1).unwrap_err();
        assert_eq!(error.message, format!("gjc sdk session raw exited 1 (1 bytes of stdout): {}", "가".repeat(300)));
        // 서로게이트 쌍(이모지, 2단위)이 경계에 걸리면 반쪽은 대체 문자가 된다.
        let emoji = format!("{}😀", "a".repeat(299));
        assert_eq!(slice_utf16(&emoji, 300), format!("{}\u{FFFD}", "a".repeat(299)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn 실행할_수_없는_명령은_cli_failed다() {
        let cli = SdkCli::new(SdkCliOptions { command: v(&["/nonexistent/gjc-sdk-cli-test"]), agent_dir: "/tmp".into(), timeout_ms: None });
        let error = cli.query("abc", "/tmp", "q").await.unwrap_err();
        assert_eq!(error.code, "cli_failed");
        let empty = SdkCli::new(SdkCliOptions { command: vec![], agent_dir: "/tmp".into(), timeout_ms: None });
        // 비어 있는 명령도 `sdk` 등이 붙으므로 실행은 시도되고 실패한다.
        assert!(empty.query("abc", "/tmp", "q").await.is_err());
    }
}

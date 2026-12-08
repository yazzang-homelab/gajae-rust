//! `/aside` — Aside CLI 찾기와 실행(원본 `slash-commands/helpers/aside.ts`의 `handleAsideAcp`).
//!
//! 설치기는 절대 돌리지 않고 찾기만 한다. TUI는 원본처럼 `runtime.output`(= 상태 줄)으로, print 모드는 원본
//! `localHeadless: true`처럼 표준출력으로 낸다. 실행 실패의 종료 코드는 원본 `{ consumed: true, exitCode }`와 같다.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gjc_core::sanitize::sanitize_text;
use gjc_tui::autocomplete::sanitize_display_line;

pub const INSTALL_URL: &str = "https://releases.aside.com/install.sh";
pub const INSTALL_COMMAND: &str = "curl -fsSL https://releases.aside.com/install.sh | bash";
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
const EXEC_TIMEOUT: Duration = Duration::from_secs(10 * 60);

pub const USAGE: &str = "Aside CLI (explicit opt-in; does not enable GJC browser-control by default)
  /aside                         Show CLI path and usage
  /aside <prompt>                Run `aside exec <prompt>`
  /aside exec [args]             Pass argv through to `aside exec`
  /aside repl                    Not available inside GJC; run `aside repl` in a terminal
  /aside mcp                     Print MCP registration using the resolved CLI path
  /aside account [args]          Run `aside account` (list/status/use)
  /aside help                    Show this help";

/// 원본 `asideCliCandidates`.
fn candidates(home: &Path) -> [PathBuf; 2] {
    [home.join(".local").join("bin").join("aside"), home.join(".aside").join("cli").join("Aside CLI.app").join("Contents").join("MacOS").join("aside")]
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        && std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
}

/// 원본 `isSafeAsideCliPath`.
fn is_safe(path: &str) -> bool {
    sanitize_text(path) == path && !path.contains(['\r', '\n'])
}

/// 원본 `Bun.which`: PATH의 앞쪽부터 실행 가능한 파일.
fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|c| is_executable(c)))
}

/// 원본 `probeAsideCli`: 찾으면 경로, 못 찾으면 훑은 곳 목록.
fn probe(home: &Path) -> Result<String, Vec<String>> {
    let cands = candidates(home);
    for c in &cands {
        let s = c.to_string_lossy();
        if is_executable(c) && is_safe(&s) {
            return Ok(s.into_owned());
        }
    }
    if let Some(p) = which("aside") {
        let s = p.to_string_lossy();
        if is_safe(&s) {
            return Ok(s.into_owned());
        }
    }
    let mut searched: Vec<String> = cands.iter().map(|c| c.to_string_lossy().into_owned()).collect();
    searched.push("PATH (aside)".into());
    Err(searched)
}

/// 원본 `posixQuote`.
pub fn posix_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    if value.chars().all(|c| c.is_ascii_alphanumeric() || "_./:-".contains(c)) {
        return value.into();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 원본 `windowsPowerShellQuote`: PowerShell 단일 인용 문자열에서 ASCII `'`와
/// 유니코드 곱슬 따옴표(`U+2018`–`U+201B`)를 모두 두 번 겹쳐 이스케이프한다.
#[allow(dead_code)]
pub fn windows_powershell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    if value.chars().all(|c| c.is_ascii_alphanumeric() || "_./:\\-".contains(c)) {
        return value.into();
    }
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for ch in value.chars() {
        escaped.push(ch);
        if matches!(ch, '\'' | '\u{2018}'..='\u{201B}') {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

/// 원본 `parseAsideArgv`: 따옴표·역슬래시를 셸처럼 풀고, 덜 닫힌 입력은 거절한다.
pub fn parse_argv(input: &str) -> Result<Vec<String>, &'static str> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            started = true;
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                escaped = true;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' => {
                escaped = true;
                started = true;
            }
            ' ' | '\t' => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            _ => {
                current.push(ch);
                started = true;
            }
        }
    }
    if escaped {
        return Err("unfinished escape");
    }
    if quote.is_some() {
        return Err("unterminated quote");
    }
    if started {
        args.push(current);
    }
    Ok(args)
}

/// 원본 `formatAsideMissingCli`.
fn missing_cli(searched: &[String]) -> String {
    let mut lines = vec!["Aside CLI was not found.".to_string(), "Looked in:".into()];
    lines.extend(searched.iter().map(|s| format!("  - {s}")));
    lines.push("Install with:".into());
    lines.push(format!("  {INSTALL_COMMAND}"));
    lines.push(format!("Docs: {INSTALL_URL}"));
    lines.push("Then retry /aside, or register MCP with the concrete binary path.".into());
    lines.join("\n")
}

/// 원본 `formatAsideMcpRegistration`.
pub fn mcp_registration(cli_path: &str) -> String {
    let safe = sanitize_text(cli_path).replace(['\r', '\n'], " ");
    [
        format!("Aside CLI: {safe}"),
        "`/aside mcp` does not start a stdio server inside GJC.".into(),
        "Register the user-owned MCP definition with the resolved binary:".into(),
        format!("  gjc mcp add aside {} mcp --project", posix_quote(&safe)),
        "Inspect the redacted record with `gjc mcp list --json`.".into(),
        "Do not paste cookies, screenshots, or private Aside profile paths into issues or PRs.".into(),
    ]
    .join("\n")
}

struct ExecResult {
    stdout: String,
    stderr: String,
    code: i32,
    killed: bool,
}

/// 원본 `execCommand(cmd, args, cwd, { timeout })`: 출력을 모으고 시간이 넘으면 죽인다.
fn exec(cmd: &str, args: &[String], cwd: &Path, timeout: Duration) -> std::io::Result<ExecResult> {
    let mut child = Command::new(cmd).args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut out = child.stdout.take().expect("stdout");
    let mut err = child.stderr.take().expect("stderr");
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let start = Instant::now();
    let mut killed = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            killed = true;
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    Ok(ExecResult { stdout, stderr, code: status.code().unwrap_or(1), killed })
}

/// 원본 `formatExecOutput`.
fn format_exec_output(r: &ExecResult) -> String {
    let body = [sanitize_text(&r.stdout).trim().to_string(), sanitize_text(&r.stderr).trim().to_string()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
    if r.killed {
        return if body.is_empty() { "Aside CLI timed out or was cancelled.".into() } else { format!("{body}\nAside CLI timed out or was cancelled.") };
    }
    if body.is_empty() {
        return if r.code == 0 { "Aside CLI exited 0 with no output.".into() } else { format!("Aside CLI exited {} with no output.", r.code) };
    }
    if r.code != 0 {
        return format!("{body}\n(exit {})", r.code);
    }
    body
}

/// 원본 `runCli`: (출력, 실패 시 종료 코드).
fn run_cli(cli: &str, args: Vec<String>, cwd: &Path, timeout: Duration) -> (String, Option<u8>) {
    match exec(cli, &args, cwd, timeout) {
        Ok(r) => {
            let code = (r.code != 0 || r.killed).then_some(if r.code != 0 { r.code as u8 } else { 1 });
            (format_exec_output(&r), code)
        }
        Err(e) => (format!("Aside CLI failed: {e}"), None),
    }
}

/// 원본 `parseSubcommand`: 첫 공백에서 나누고 동사를 소문자로.
fn parse_subcommand(input: &str) -> (String, String) {
    let trimmed = input.trim();
    match trimmed.find(char::is_whitespace) {
        None => (trimmed.to_lowercase(), String::new()),
        Some(i) => (trimmed[..i].to_lowercase(), trimmed[i..].trim().to_string()),
    }
}

/// 원본 `handleAsideAcp`. 돌려주는 것은 (낼 글, 종료 코드).
pub fn handle(args: &str, cwd: &Path, home: &Path) -> (String, Option<u8>) {
    let (verb, rest) = parse_subcommand(args);
    if matches!(verb.as_str(), "help" | "-h" | "--help") {
        return (USAGE.into(), None);
    }
    let probe = probe(home);
    if verb == "mcp" {
        if !rest.is_empty() {
            return ("Usage: /aside mcp".into(), None);
        }
        return match &probe {
            Ok(p) => (mcp_registration(p), None),
            Err(s) => (missing_cli(s), None),
        };
    }
    if verb == "repl" {
        if !rest.is_empty() {
            return ("Usage: /aside repl".into(), None);
        }
        return match &probe {
            Ok(p) => (format!("`/aside repl` needs a real terminal TTY.\nRun this outside GJC: {} repl", posix_quote(p)), None),
            Err(s) => (missing_cli(s), None),
        };
    }
    if verb.is_empty() {
        let path = match probe {
            Ok(p) => p,
            Err(s) => return (format!("{}\n\n{USAGE}", missing_cli(&s)), None),
        };
        let mut lines = vec![format!("Aside CLI: {path}")];
        if let Ok(v) = exec(&path, &["--version".to_string()], cwd, STATUS_TIMEOUT) {
            let out = sanitize_display_line(&v.stdout);
            let label = if out.trim().is_empty() { sanitize_display_line(&v.stderr) } else { out };
            let label = label.trim();
            if v.code == 0 && !label.is_empty() {
                lines.push(format!("Version: {}", label.split('\n').next().unwrap_or("")));
            }
        }
        lines.push(USAGE.into());
        return (lines.join("\n"), None);
    }
    let path = match probe {
        Ok(p) => p,
        Err(s) => return (missing_cli(&s), None),
    };
    let parsed = |text: &str| parse_argv(text).map_err(|e| (format!("Invalid Aside arguments: {e}."), None));
    match verb.as_str() {
        "account" => match parsed(&rest) {
            Ok(a) => run_cli(&path, std::iter::once("account".to_string()).chain(a).collect(), cwd, STATUS_TIMEOUT),
            Err(e) => e,
        },
        "exec" => match parsed(&rest) {
            Ok(a) if a.is_empty() => ("Usage: /aside exec [args] <prompt>".into(), None),
            Ok(a) => run_cli(&path, std::iter::once("exec".to_string()).chain(a).collect(), cwd, EXEC_TIMEOUT),
            Err(e) => e,
        },
        v if v.starts_with('-') => match parsed(args) {
            Ok(a) => run_cli(&path, std::iter::once("exec".to_string()).chain(a).collect(), cwd, EXEC_TIMEOUT),
            Err(e) => e,
        },
        _ => run_cli(&path, vec!["exec".into(), args.trim().to_string()], cwd, EXEC_TIMEOUT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 인자_분해는_원본과_같다() {
        assert_eq!(parse_argv(r#"a "b c" 'd e' f\ g"#).unwrap(), vec!["a", "b c", "d e", "f g"]);
        assert_eq!(parse_argv(r#""x\"y""#).unwrap(), vec!["x\"y"]);
        assert_eq!(parse_argv("''").unwrap(), vec![""]);
        assert_eq!(parse_argv("'a").unwrap_err(), "unterminated quote");
        assert_eq!(parse_argv("a\\").unwrap_err(), "unfinished escape");
        assert_eq!(posix_quote("/a/b-c"), "/a/b-c");
        assert_eq!(posix_quote("/a b/it's"), "'/a b/it'\\''s'");
        assert_eq!(windows_powershell_quote(""), "''");
        assert_eq!(windows_powershell_quote(r"C:\bin\aside.exe"), r"C:\bin\aside.exe");
        assert_eq!(windows_powershell_quote("it's \u{2018}a\u{2019} \u{201A}b\u{201B}"), "'it''s \u{2018}\u{2018}a\u{2019}\u{2019} \u{201A}\u{201A}b\u{201B}\u{201B}'");
    }

    #[test]
    fn 가짜_cli로_실행_경로를_따른다() {
        let dir = std::env::temp_dir().join(format!("aside-test-{}", std::process::id()));
        let bin = dir.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cli = bin.join("aside");
        std::fs::write(&cli, "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'aside 1.2.3'; exit 0; fi\necho \"args:$*\"\n[ \"$2\" = fail ] && exit 3\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli_s = cli.to_string_lossy().to_string();
        let (out, code) = handle("", &dir, &dir);
        assert!(out.starts_with(&format!("Aside CLI: {cli_s}\nVersion: aside 1.2.3\nAside CLI (explicit")), "{out}");
        assert_eq!(code, None);
        assert_eq!(handle("hello world", &dir, &dir), ("args:exec hello world".into(), None));
        assert_eq!(handle("exec fail", &dir, &dir), ("args:exec fail\n(exit 3)".into(), Some(3)));
        assert_eq!(handle("exec", &dir, &dir), ("Usage: /aside exec [args] <prompt>".into(), None));
        assert_eq!(handle("account 'x", &dir, &dir), ("Invalid Aside arguments: unterminated quote.".into(), None));
        assert!(handle("mcp", &dir, &dir).0.contains(&format!("gjc mcp add aside {cli_s} mcp --project")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

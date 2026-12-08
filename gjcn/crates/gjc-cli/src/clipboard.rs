//! 클립보드 전송·읽기 및 붙여넣은 이미지 경로 파싱(원본 `utils/clipboard.ts`,
//! `utils/mac-file-urls.applescript`, `utils/pasted-image-path.ts`).
//!
//! 전송 방식은 `clipboard.transport`(`auto`·`native`·`osc52`·`ssh`), ssh 호스트는
//! `clipboard.sshHost`이며 `--clipboard-transport`·`--clipboard-ssh-host`가 이 두 설정을 덮어쓴다.
//! 겹치는 네이티브 쓰기는 직렬화하여 마지막 호출이 클립보드에 남도록 보장한다(`clipboardWriteChain`).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use gjc_session::{Paths, Settings};
use regex::Regex;

const SSH_OPERATION_TIMEOUT: Duration = Duration::from_millis(5000);
const SSH_CONNECT_TIMEOUT_S: u32 = 3;
const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_millis(2000);
const TERMUX_TIMEOUT: Duration = Duration::from_millis(5000);
const POWERSHELL_TIMEOUT: Duration = Duration::from_millis(5000);
/// 보낼 글의 상한(1 MiB).
const CLIPBOARD_TEXT_MAX_BYTES: usize = 1024 * 1024;
/// 붙여넣은 이미지 경로 파싱 상한(원본 `pasted-image-path.ts`).
pub const MAX_PASTED_IMAGE_COUNT: usize = 16;
pub const MAX_PASTED_IMAGE_PASTE_CHARACTERS: usize = 1024 * 1024;
pub const MAX_PASTED_IMAGE_PATH_CHARACTERS: usize = 32 * 1024;

/// 원본 `utils/mac-file-urls.applescript`: Finder Cmd+C로 복사한 `public.file-url` 목록을
/// POSIX 경로 줄들로 읽는다. `clipboard info for «class furl»`로 일반 텍스트 HFS 오변환을 막는다.
pub const MAC_FILE_URL_SCRIPT: &str = r#"on run
	set output to ""
	try
		if (clipboard info for «class furl») is {} then return output
		set theClip to the clipboard as «class furl»
		if class of theClip is list then
			repeat with anItem in theClip
				try
					set output to output & POSIX path of anItem & linefeed
				end try
			end repeat
		else
			try
				set output to output & POSIX path of theClip & linefeed
			end try
		end if
	end try
	return output
end run
"#;

/// PowerShell UTF-8 클립보드 텍스트 읽기 스크립트(원본 `POWERSHELL_TEXT_SCRIPT`).
const POWERSHELL_TEXT_SCRIPT: &str = "\n$ErrorActionPreference = 'Stop'\n[Console]::OutputEncoding = [Text.Encoding]::UTF8\n[Console]::Out.Write([string](Get-Clipboard -Raw))\n";

/// 겹치는 네이티브 클립보드 쓰기를 직렬화하는 프로세스 전역 락(원본 `clipboardWriteChain`).
static CLIPBOARD_WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

static IMAGE_EXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(?:png|jpe?g|gif|webp)$").expect("image ext regex"));
static CLIPBOARD_TEMP_BASENAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^clipboard-\d{4}-\d{2}-\d{2}-\d{6}-[A-Za-z0-9-]+\.(?:png|jpe?g|gif|webp)$")
        .expect("clipboard temp regex")
});

/// 원본 `ClipboardDeliveryOutcome`.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// ssh 전송: 원격 `pbcopy`가 성공으로 끝났다.
    Verified,
    /// 그 밖의 전송: 읽어 와 확인하지 못한다. `reason`에 `failed`·`rejected`가 들어 있으면 전달이 안 된 것이다.
    Attempted { transport: &'static str, reason: String },
}

/// 원본 `getClipboardTransportConfig`.
fn config(paths: &Paths, cwd: &Path) -> (String, String) {
    let settings = Settings::load(paths, cwd);
    let transport = settings.get_str("clipboard.transport").unwrap_or("auto").to_string();
    let host = settings.get_str("clipboard.sshHost").unwrap_or_default().to_string();
    (transport, host)
}

/// 원본 `SSH_HOST_PATTERN`(`/^[A-Za-z0-9][A-Za-z0-9._-]*$/`).
fn valid_ssh_host(host: &str) -> bool {
    let mut chars = host.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// 원본 `validateOutboundClipboardText`: NUL 바이트와 상한 초과를 ssh를 띄우기 전에 거절한다.
fn validate_outbound_text(text: &str) -> Result<(), String> {
    if text.contains('\0') {
        return Err("Clipboard text contains a NUL byte; rejecting.".into());
    }
    if text.len() > CLIPBOARD_TEXT_MAX_BYTES {
        return Err(format!(
            "Clipboard text exceeds the {CLIPBOARD_TEXT_MAX_BYTES}-byte limit (got {}).",
            text.len()
        ));
    }
    Ok(())
}

/// 자식 프로세스를 제한 시간 안에 실행하고 stdout 바이트를 수집한다(원본 `spawnCapture`).
/// 시간 초과 시 자식을 종료하고 오류를 돌려주어 행(hang)으로 TUI가 멈추는 일을 막는다.
pub(crate) fn spawn_capture_bytes(
    cmd: &str,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(cmd);
    command.args(args).stdout(Stdio::piped()).stderr(Stdio::null());
    if input.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command.spawn().map_err(|e| format!("{cmd} failed to spawn: {e}"))?;
    let writer = if let Some(bytes) = input {
        let payload = bytes.to_vec();
        let mut stdin = child.stdin.take();
        Some(std::thread::spawn(move || {
            let res = stdin.as_mut().map(|s| s.write_all(&payload));
            drop(stdin);
            res.transpose().map(|_| ())
        }))
    } else {
        None
    };
    let stdout_reader = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(w) = writer {
                    let _ = w.join();
                }
                if let Some(r) = stdout_reader {
                    let _ = r.join();
                }
                return Err(format!("{cmd} timed out after {}ms", timeout.as_millis()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{cmd} wait failed: {e}"));
            }
        }
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let stdout = stdout_reader.and_then(|r| r.join().ok()).unwrap_or_default();
    if !status.success() {
        let rc = status.code().map_or_else(|| "signal".to_string(), |c| c.to_string());
        return Err(format!("{cmd} exited with code {rc}"));
    }
    Ok(stdout)
}

fn spawn_capture(cmd: &str, args: &[&str], input: Option<&str>, timeout: Duration) -> Result<String, String> {
    let bytes = spawn_capture_bytes(cmd, args, input.map(str::as_bytes), timeout)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 원본 `runSshClipboardCommand("pbcopy", text)`.
fn copy_via_ssh(host: &str, text: &str) -> Result<(), String> {
    validate_outbound_text(text)?;
    if !valid_ssh_host(host) {
        return Err(
            "Invalid clipboard SSH host: must be a non-empty alias with no whitespace, control characters, or leading dash."
                .into(),
        );
    }
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            &format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_S}"),
            "--",
            host,
            "pbcopy",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn ssh for clipboard pbcopy: {e} (host={host})."))?;
    let mut stdin = child.stdin.take();
    let payload = text.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let result = stdin.as_mut().map(|s| s.write_all(&payload));
        drop(stdin);
        result.transpose().map(|_| ())
    });
    let drain = |stream: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = stream {
                let _ = s.read_to_end(&mut buf);
            }
        })
    };
    let out = drain(child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>));
    let deadline = Instant::now() + SSH_OPERATION_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Mac clipboard pbcopy timed out after {}ms (host={host}).",
                    SSH_OPERATION_TIMEOUT.as_millis()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("Mac clipboard pbcopy failed ({e}, host={host}).")),
        }
    };
    let _ = out.join();
    let _ = err.join();
    if let Ok(Err(e)) = writer.join() {
        return Err(format!("Failed to write to ssh stdin for clipboard pbcopy: {e}"));
    }
    if !status.success() {
        let rc = status.code().map_or_else(|| "signal".to_string(), |c| c.to_string());
        return Err(format!("Mac clipboard pbcopy failed (rc={rc}, host={host})."));
    }
    Ok(())
}

/// 원본 `pasteFromClipboardViaSsh`: `ssh -o BatchMode=yes -o ConnectTimeout=3 -- <host> pbpaste`.
pub fn paste_via_ssh(host: &str) -> Result<String, String> {
    if !valid_ssh_host(host) {
        return Err(
            "Invalid clipboard SSH host: must be a non-empty alias with no whitespace, control characters, or leading dash."
                .into(),
        );
    }
    let timeout_arg = format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_S}");
    spawn_capture(
        "ssh",
        &["-o", "BatchMode=yes", "-o", &timeout_arg, "--", host, "pbpaste"],
        None,
        SSH_OPERATION_TIMEOUT,
    )
    .map_err(|e| format!("Mac clipboard pbpaste failed ({e}, host={host})."))
}

/// 원본 `pasteFromClipboard`: `clipboard.transport == "ssh"`일 때만 원격 호스트에서 텍스트를 읽어 반환하고,
/// 그 외 전송 모드에서는 `Ok(None)`을 반환한다.
pub fn paste_from_clipboard(paths: &Paths, cwd: &Path) -> Result<Option<String>, String> {
    let (transport, host) = config(paths, cwd);
    if transport != "ssh" {
        return Ok(None);
    }
    paste_via_ssh(&host).map(Some)
}

/// 직렬화된 쓰기 작업 하나를 실행한다(테스트에서 겹치는 쓰기 순서를 검증하는 데도 쓴다).
pub(crate) fn run_serialized_write<T>(op: impl FnOnce() -> T) -> T {
    let _guard = CLIPBOARD_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    op()
}

/// 원본 `copyToClipboardNative`: 겹치는 쓰기를 직렬화하고 Termux는 제한 시간(5초)으로 논블로킹 실행한다.
fn copy_native(text: &str) -> bool {
    run_serialized_write(|| {
        if std::env::var_os("TERMUX_VERSION").is_some()
            && spawn_capture("termux-clipboard-set", &[], Some(text), TERMUX_TIMEOUT).is_ok()
        {
            return true;
        }
        if cfg!(target_os = "macos") {
            return spawn_capture("pbcopy", &[], Some(text), DEFAULT_CAPTURE_TIMEOUT).is_ok();
        }
        [
            ("wl-copy", &[][..]),
            ("xclip", &["-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ]
        .iter()
        .any(|(cmd, args)| spawn_capture(cmd, args, Some(text), DEFAULT_CAPTURE_TIMEOUT).is_ok())
    })
}

/// 원본 `copyToClipboard`. `emit_osc52`는 터미널에 OSC 52 글을 쓰고 받아들여졌는지 돌려준다.
pub fn copy(
    paths: &Paths,
    cwd: &Path,
    text: &str,
    emit_osc52: &mut dyn FnMut(&str) -> bool,
) -> Result<Outcome, String> {
    let (transport, host) = config(paths, cwd);
    let osc52 = |emit: &mut dyn FnMut(&str) -> bool| {
        use base64::Engine;
        emit(&format!(
            "\x1b]52;c;{}\x07",
            base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
        ))
    };
    match transport.as_str() {
        "ssh" => copy_via_ssh(&host, text).map(|()| Outcome::Verified),
        "osc52" => {
            let delivered = osc52(emit_osc52);
            Ok(Outcome::Attempted {
                transport: "osc52",
                reason: if delivered {
                    "terminal accepted write; no read-back"
                } else {
                    "terminal rejected write"
                }
                .into(),
            })
        }
        "native" => {
            let delivered = copy_native(text);
            Ok(Outcome::Attempted {
                transport: "native",
                reason: if delivered {
                    "native API provides no read-back verification"
                } else {
                    "native clipboard API failed"
                }
                .into(),
            })
        }
        _ => {
            let osc = osc52(emit_osc52);
            let native = copy_native(text);
            Ok(Outcome::Attempted {
                transport: "auto",
                reason: format!(
                    "OSC52 {}; native {}; no read-back verification",
                    if osc { "accepted" } else { "failed" },
                    if native { "accepted" } else { "failed" }
                ),
            })
        }
    }
}

fn is_wsl() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some() {
        return true;
    }
    std::fs::read_to_string("/proc/version")
        .ok()
        .is_some_and(|v| v.to_ascii_lowercase().contains("microsoft"))
}

fn read_text_via_powershell() -> Option<String> {
    let stdout = spawn_capture(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", POWERSHELL_TEXT_SCRIPT],
        None,
        POWERSHELL_TIMEOUT,
    )
    .ok()?;
    Some(stdout.replace("\r\n", "\n"))
}

fn read_text_from_x11() -> Result<String, String> {
    spawn_capture("xclip", &["-selection", "clipboard", "-o"], None, DEFAULT_CAPTURE_TIMEOUT)
        .or_else(|_| spawn_capture("xsel", &["--clipboard", "--output"], None, DEFAULT_CAPTURE_TIMEOUT))
}

/// 원본 `readMacFileUrlsFromClipboard`: macOS Finder에서 복사한 `public.file-url` 경로 목록을 읽는다.
/// 비-macOS이거나 `clipboard.transport == "ssh"`이면 빈 목록을 돌려준다.
pub fn read_mac_file_urls(paths: &Paths, cwd: &Path) -> Vec<String> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let (transport, _) = config(paths, cwd);
    if transport == "ssh" {
        return Vec::new();
    }
    let Ok(stdout) = spawn_capture("osascript", &["-"], Some(MAC_FILE_URL_SCRIPT), DEFAULT_CAPTURE_TIMEOUT) else {
        return Vec::new();
    };
    parse_mac_file_url_output(&stdout)
}

pub(crate) fn parse_mac_file_url_output(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// 원본 `readTextFromClipboard`: Ctrl+V 스마트 붙여넣기의 텍스트 폴백.
/// `ssh` 전송이면 원격 호스트의 `pbpaste`를 읽고 실패 시 오류를 돌려준다(로컬 폴백 없음).
pub fn read_text(paths: &Paths, cwd: &Path) -> Result<String, String> {
    let (transport, host) = config(paths, cwd);
    if transport == "ssh" {
        return paste_via_ssh(&host);
    }
    if cfg!(target_os = "macos") {
        return Ok(spawn_capture("pbpaste", &[], None, DEFAULT_CAPTURE_TIMEOUT).unwrap_or_default());
    }
    if cfg!(target_os = "windows") {
        return Ok(read_text_via_powershell().unwrap_or_default());
    }
    if std::env::var_os("TERMUX_VERSION").is_some() {
        return Ok(
            spawn_capture("termux-clipboard-get", &[], None, DEFAULT_CAPTURE_TIMEOUT).unwrap_or_default(),
        );
    }
    if is_wsl()
        && let Some(text) = read_text_via_powershell()
    {
        return Ok(text);
    }
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    if has_wayland {
        if let Ok(text) = spawn_capture(
            "wl-paste",
            &["--type", "text", "--no-newline"],
            None,
            DEFAULT_CAPTURE_TIMEOUT,
        ) {
            return Ok(text);
        }
        if has_x11
            && let Ok(text) = read_text_from_x11()
        {
            return Ok(text);
        }
    } else if has_x11
        && let Ok(text) = read_text_from_x11()
    {
        return Ok(text);
    }
    Ok(String::new())
}

/// 클립보드의 이미지(바이트, 알린 MIME 형식)를 읽는다(원본 `readImageFromClipboard`).
pub fn read_image(paths: &Paths, cwd: &Path) -> Result<Option<(Vec<u8>, String)>, String> {
    let (transport, _) = config(paths, cwd);
    if transport == "ssh" {
        return Ok(None);
    }
    let pick = |types: &str| {
        types
            .lines()
            .map(str::trim)
            .find(|t| t.starts_with("image/"))
            .map(str::to_string)
    };
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        && let Ok(listed) = spawn_capture("wl-paste", &["--list-types"], None, DEFAULT_CAPTURE_TIMEOUT)
    {
        let Some(kind) = pick(&listed) else { return Ok(None) };
        let bytes = spawn_capture_bytes(
            "wl-paste",
            &["--no-newline", "--type", &kind],
            None,
            DEFAULT_CAPTURE_TIMEOUT,
        )?;
        return Ok(Some((bytes, kind)));
    }
    if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        && let Ok(listed) = spawn_capture(
            "xclip",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"],
            None,
            DEFAULT_CAPTURE_TIMEOUT,
        )
    {
        let Some(kind) = pick(&listed) else { return Ok(None) };
        let bytes = spawn_capture_bytes(
            "xclip",
            &["-selection", "clipboard", "-t", &kind, "-o"],
            None,
            DEFAULT_CAPTURE_TIMEOUT,
        )?;
        return Ok(Some((bytes, kind)));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// `utils/pasted-image-path.ts` 1:1 이식
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PastedImagePathParseResult {
    Paths { paths: Vec<String>, requires_confirmation: bool },
    TooMany { max_candidates: usize },
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PastedImageReferenceRange {
    pub image_index: usize,
    pub start_col: usize,
    pub end_col: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathListState {
    Normal,
    Escape,
    SingleQuote,
    DoubleQuote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EscapeReturn {
    Normal,
    DoubleQuote,
}

enum TokenizeResult {
    Candidates(Vec<String>),
    TooMany { max_candidates: usize, candidates: Vec<String> },
    Invalid,
}

/// 원본 `imageFilePathsFromList`: 절대 POSIX 경로 중 이미지 확장자를 가진 것만 순서대로 돌려준다.
pub fn image_file_paths_from_list(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|candidate| candidate.starts_with('/') && IMAGE_EXT_RE.is_match(candidate))
        .cloned()
        .collect()
}

fn decode_file_url(candidate: &str, allow_remote_host: bool) -> Option<String> {
    let url = url::Url::parse(candidate).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    if !allow_remote_host
        && let Some(host) = url.host_str()
        && !host.is_empty()
        && host != "localhost"
    {
        return None;
    }
    let path = url.to_file_path().ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn expand_home(candidate: &str, home_dir: Option<&Path>) -> String {
    if let Some(rest) = candidate.strip_prefix("~/")
        && let Some(home) = home_dir
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    candidate.to_string()
}

fn decode_list_token(candidate: &str, home_dir: Option<&Path>) -> Option<String> {
    let decoded = if candidate.starts_with("file://") {
        decode_file_url(candidate, false)?
    } else {
        candidate.to_string()
    };
    Some(expand_home(&decoded, home_dir))
}

fn is_ascii_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

fn tokenize_pasted_path_candidates(
    text: &str,
    home_dir: Option<&Path>,
    max_candidates: usize,
    require_complete_payload: bool,
) -> TokenizeResult {
    if text.chars().count() > MAX_PASTED_IMAGE_PASTE_CHARACTERS {
        return TokenizeResult::Invalid;
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut state = PathListState::Normal;
    let mut escape_return = EscapeReturn::Normal;
    let mut candidate = String::new();
    let mut candidate_chars = 0usize;
    let mut candidate_started = false;

    for ch in text.chars() {
        match state {
            PathListState::Escape => {
                candidate.push(ch);
                candidate_chars += 1;
                if candidate_chars > MAX_PASTED_IMAGE_PATH_CHARACTERS {
                    return TokenizeResult::Invalid;
                }
                state = match escape_return {
                    EscapeReturn::Normal => PathListState::Normal,
                    EscapeReturn::DoubleQuote => PathListState::DoubleQuote,
                };
            }
            PathListState::SingleQuote => {
                if ch == '\'' {
                    state = PathListState::Normal;
                } else {
                    candidate.push(ch);
                    candidate_chars += 1;
                    if candidate_chars > MAX_PASTED_IMAGE_PATH_CHARACTERS {
                        return TokenizeResult::Invalid;
                    }
                }
            }
            PathListState::DoubleQuote => {
                if ch == '"' {
                    state = PathListState::Normal;
                } else if ch == '\\' {
                    escape_return = EscapeReturn::DoubleQuote;
                    state = PathListState::Escape;
                } else {
                    candidate.push(ch);
                    candidate_chars += 1;
                    if candidate_chars > MAX_PASTED_IMAGE_PATH_CHARACTERS {
                        return TokenizeResult::Invalid;
                    }
                }
            }
            PathListState::Normal => {
                if is_ascii_ws(ch) {
                    if candidate_started {
                        if candidate.is_empty() {
                            return TokenizeResult::Invalid;
                        }
                        if !require_complete_payload && candidates.len() >= max_candidates {
                            return TokenizeResult::TooMany { max_candidates, candidates };
                        }
                        let Some(decoded) = decode_list_token(&candidate, home_dir) else {
                            return TokenizeResult::Invalid;
                        };
                        candidates.push(decoded);
                        candidate.clear();
                        candidate_chars = 0;
                        candidate_started = false;
                    }
                } else if ch == '\'' {
                    if !candidate_started {
                        if !require_complete_payload && candidates.len() >= max_candidates {
                            return TokenizeResult::TooMany { max_candidates, candidates };
                        }
                        candidate_started = true;
                    }
                    state = PathListState::SingleQuote;
                } else if ch == '"' {
                    if !candidate_started {
                        if !require_complete_payload && candidates.len() >= max_candidates {
                            return TokenizeResult::TooMany { max_candidates, candidates };
                        }
                        candidate_started = true;
                    }
                    state = PathListState::DoubleQuote;
                } else if ch == '\\' {
                    if !candidate_started {
                        if !require_complete_payload && candidates.len() >= max_candidates {
                            return TokenizeResult::TooMany { max_candidates, candidates };
                        }
                        candidate_started = true;
                    }
                    escape_return = EscapeReturn::Normal;
                    state = PathListState::Escape;
                } else {
                    if !candidate_started {
                        if !require_complete_payload && candidates.len() >= max_candidates {
                            return TokenizeResult::TooMany { max_candidates, candidates };
                        }
                        candidate_started = true;
                    }
                    candidate.push(ch);
                    candidate_chars += 1;
                    if candidate_chars > MAX_PASTED_IMAGE_PATH_CHARACTERS {
                        return TokenizeResult::Invalid;
                    }
                }
            }
        }
    }

    if state != PathListState::Normal {
        return TokenizeResult::Invalid;
    }
    if candidate_started {
        if candidate.is_empty() {
            return TokenizeResult::Invalid;
        }
        if !require_complete_payload && candidates.len() >= max_candidates {
            return TokenizeResult::TooMany { max_candidates, candidates };
        }
        let Some(decoded) = decode_list_token(&candidate, home_dir) else {
            return TokenizeResult::Invalid;
        };
        candidates.push(decoded);
    }
    if candidates.len() > max_candidates {
        return TokenizeResult::TooMany { max_candidates, candidates };
    }
    if candidates.is_empty() {
        TokenizeResult::Invalid
    } else {
        TokenizeResult::Candidates(candidates)
    }
}

fn lexical_resolve(cwd: &Path, candidate: &str) -> PathBuf {
    let base = if Path::new(candidate).is_absolute() {
        PathBuf::from(candidate)
    } else {
        cwd.join(candidate)
    };
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_recognized_clipboard_temp_path(path: &Path, temp_root: &Path) -> bool {
    let resolved = lexical_resolve(Path::new("/"), &path.to_string_lossy());
    let temp = lexical_resolve(Path::new("/"), &temp_root.to_string_lossy());
    if resolved != temp && !resolved.starts_with(&temp) {
        return false;
    }
    resolved
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|base| CLIPBOARD_TEMP_BASENAME_RE.is_match(base))
}

fn trim_trailing_terminal_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

/// 원본 `resolvePastedImagePath`: 단일 경로는 인식된 임시 클립보드 이미지 경로만 자동 승인한다.
#[allow(dead_code)]
pub fn resolve_pasted_image_path(text: &str, cwd: &Path, home_dir: Option<&Path>) -> Option<String> {
    resolve_pasted_image_path_with_temp(text, cwd, home_dir, &std::env::temp_dir())
}

fn resolve_pasted_image_path_with_temp(
    text: &str,
    cwd: &Path,
    home_dir: Option<&Path>,
    temp_root: &Path,
) -> Option<String> {
    let trimmed = trim_trailing_terminal_newlines(text);
    if trimmed.contains('\r') || trimmed.contains('\n') {
        return None;
    }
    let TokenizeResult::Candidates(candidates) =
        tokenize_pasted_path_candidates(trimmed, home_dir, 1, false)
    else {
        return None;
    };
    if candidates.len() != 1 {
        return None;
    }
    let candidate = candidates.first()?;
    if !IMAGE_EXT_RE.is_match(candidate) {
        return None;
    }
    let resolved = lexical_resolve(cwd, candidate);
    is_recognized_clipboard_temp_path(&resolved, temp_root)
        .then(|| resolved.to_string_lossy().into_owned())
}

/// 원본 `parsePastedImagePaths`: 붙여넣은 경로 목록을 파일시스템 접근 없이 판별한다.
pub fn parse_pasted_image_paths(
    text: &str,
    cwd: &Path,
    home_dir: Option<&Path>,
) -> Option<PastedImagePathParseResult> {
    parse_pasted_image_paths_with_temp(text, cwd, home_dir, &std::env::temp_dir())
}

pub(crate) fn parse_pasted_image_paths_with_temp(
    text: &str,
    cwd: &Path,
    home_dir: Option<&Path>,
    temp_root: &Path,
) -> Option<PastedImagePathParseResult> {
    match tokenize_pasted_path_candidates(text, home_dir, MAX_PASTED_IMAGE_COUNT, true) {
        TokenizeResult::TooMany { max_candidates, candidates } => {
            if candidates.iter().any(|c| !IMAGE_EXT_RE.is_match(c)) {
                return None;
            }
            Some(PastedImagePathParseResult::TooMany { max_candidates })
        }
        TokenizeResult::Invalid => None,
        TokenizeResult::Candidates(candidates) => {
            if candidates.len() == 1 {
                let resolved = resolve_pasted_image_path_with_temp(text, cwd, home_dir, temp_root)?;
                return Some(PastedImagePathParseResult::Paths {
                    paths: vec![resolved],
                    requires_confirmation: false,
                });
            }
            let mut paths = Vec::with_capacity(candidates.len());
            for candidate in &candidates {
                if !IMAGE_EXT_RE.is_match(candidate) {
                    return None;
                }
                paths.push(lexical_resolve(cwd, candidate).to_string_lossy().into_owned());
            }
            Some(PastedImagePathParseResult::Paths { paths, requires_confirmation: true })
        }
    }
}

/// 원본 `formatPastedImageReference`.
pub fn format_pasted_image_reference(placeholder: &str, image_path: &str) -> String {
    let encoded = serde_json::to_string(image_path).unwrap_or_else(|_| format!("\"{image_path}\""));
    format!("{placeholder} source={encoded}")
}

/// `start_byte`가 `"`로 시작하는 유효한 JSON 문자열의 끝 바이트 위치(닫는 따옴표 다음)를 찾는다.
fn find_json_string_end(line: &str, start_byte: usize) -> Option<usize> {
    let rest = line.get(start_byte..)?;
    if !rest.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    for (offset, ch) in rest.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch != '"' {
            continue;
        }
        let end_byte = start_byte + offset + 1;
        let slice = line.get(start_byte..end_byte)?;
        if serde_json::from_str::<String>(slice).is_ok() {
            return Some(end_byte);
        }
        return None;
    }
    None
}

/// 원본 `findSourceValueSpans`: 토큰 시작에 선 `source="<json string>"`의 값 바이트 구간들(서로소, 오름차순).
pub fn find_source_value_spans(line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut search_from = 0usize;
    while let Some(tail) = line.get(search_from..) {
        let Some(rel) = tail.find("source=") else { break };
        let at = search_from + rel;
        let starts_token = at == 0
            || line
                .get(..at)
                .and_then(|before| before.chars().next_back())
                .is_some_and(char::is_whitespace);
        let value_start = at + "source=".len();
        if starts_token && let Some(value_end) = find_json_string_end(line, value_start) {
            spans.push((value_start, value_end));
            search_from = value_end;
            continue;
        }
        search_from = value_start;
    }
    spans
}

/// 원본 `imageReferenceNumbers`: 유효한 `source="..."` 문자열 안의 `[image N]`은 경로 일부로 보고 건너뛴다.
pub fn image_reference_numbers(text: &str) -> Vec<usize> {
    let mut numbers = Vec::new();
    for line in text.split('\n') {
        let spans = find_source_value_spans(line);
        let mut span_idx = 0usize;
        let mut cursor = 0usize;
        while let Some(tail) = line.get(cursor..) {
            let Some(rel) = tail.find("[image ") else { break };
            let start = cursor + rel;
            let after_prefix = start + "[image ".len();
            let Some(after) = line.get(after_prefix..) else { break };
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            let valid_placeholder = digits > 0
                && after.as_bytes().first().is_some_and(|&b| b != b'0')
                && after.get(digits..).is_some_and(|s| s.starts_with(']'));
            if valid_placeholder {
                while let Some(&(_, end)) = spans.get(span_idx) {
                    if end <= start {
                        span_idx += 1;
                    } else {
                        break;
                    }
                }
                let inside_source = spans
                    .get(span_idx)
                    .is_some_and(|&(s, e)| start >= s && start < e);
                if !inside_source
                    && let Some(num_str) = after.get(..digits)
                    && let Ok(n) = num_str.parse::<usize>()
                {
                    numbers.push(n);
                }
            }
            cursor = after_prefix;
        }
    }
    numbers
}

/// 원본 `locatePastedImageReferenceAroundCursor`: 커서(바이트 오프셋) 바로 앞의 `[image N]` 또는 `[image N] source="..."` 범위를 찾는다.
#[allow(dead_code)]
pub fn locate_pasted_image_reference_around_cursor(
    line: &str,
    cursor_col: usize,
) -> Option<PastedImageReferenceRange> {
    if cursor_col > line.len() || !line.is_char_boundary(cursor_col) {
        return None;
    }
    let spans = find_source_value_spans(line);
    let mut span_idx = 0usize;
    let mut cursor = 0usize;
    while let Some(tail) = line.get(cursor..) {
        let rel = tail.find("[image ")?;
        let start_col = cursor + rel;
        let after_prefix = start_col + "[image ".len();
        let after = line.get(after_prefix..)?;
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let valid = digits > 0
            && after.as_bytes().first().is_some_and(|&b| b != b'0')
            && after.get(digits..).is_some_and(|s| s.starts_with(']'));
        if !valid {
            cursor = after_prefix;
            continue;
        }
        let Ok(image_index) = after.get(..digits)?.parse::<usize>() else {
            cursor = after_prefix;
            continue;
        };
        while let Some(&(_, end)) = spans.get(span_idx) {
            if end <= start_col {
                span_idx += 1;
            } else {
                break;
            }
        }
        if let Some(&(s, e)) = spans.get(span_idx)
            && start_col >= s
            && start_col < e
        {
            cursor = e;
            continue;
        }
        let placeholder_end = after_prefix + digits + 1;
        let source_prefix = " source=";
        if line
            .get(placeholder_end..)
            .is_some_and(|rest| rest.starts_with(source_prefix))
        {
            let full_end = find_json_string_end(line, placeholder_end + source_prefix.len())?;
            if cursor_col == placeholder_end || cursor_col == full_end {
                return Some(PastedImageReferenceRange { image_index, start_col, end_col: full_end });
            }
            cursor = full_end;
            continue;
        }
        if cursor_col == placeholder_end {
            return Some(PastedImageReferenceRange { image_index, start_col, end_col: placeholder_end });
        }
        cursor = placeholder_end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn ssh_호스트_별칭은_원본_패턴만_받는다() {
        assert!(valid_ssh_host("mac.local"));
        assert!(valid_ssh_host("a_b-1"));
        assert!(!valid_ssh_host(""));
        assert!(!valid_ssh_host("-oProxyCommand=x"));
        assert!(!valid_ssh_host("a b"));
    }

    #[test]
    fn 보낼_글은_널_바이트와_상한을_거절한다() {
        assert!(validate_outbound_text("ok").is_ok());
        assert!(validate_outbound_text("a\0b").unwrap_err().contains("NUL"));
        assert!(validate_outbound_text(&"x".repeat(CLIPBOARD_TEXT_MAX_BYTES + 1)).unwrap_err().contains("exceeds"));
    }

    #[test]
    fn mac_file_url_script_has_furl_guard_and_parses_image_list() {
        assert!(MAC_FILE_URL_SCRIPT.contains("clipboard info for «class furl»"));
        let raw = "/Users/me/Desktop/shot.PNG\n\n/Users/me/notes.txt\nrelative/pic.png\n/tmp/a.webp\r\n";
        let lines = parse_mac_file_url_output(raw);
        assert_eq!(lines.len(), 4);
        assert_eq!(
            image_file_paths_from_list(&lines),
            vec!["/Users/me/Desktop/shot.PNG", "/tmp/a.webp"]
        );
    }

    #[test]
    fn image_reference_numbers_skips_placeholders_inside_source_spans() {
        let text = r#"[image 1] source="/tmp/[image 9].png" and [image 2] mysource="[image 3]""#;
        // `source="..."` starts a token so `[image 9]` inside it is skipped; `mysource=` does NOT start a token so `[image 3]` is counted.
        assert_eq!(image_reference_numbers(text), vec![1, 2, 3]);
    }

    #[test]
    fn locate_pasted_image_reference_tracks_placeholder_and_source() {
        let line = r#"check [image 1] source="/tmp/[image 9].png" ok"#;
        let end_of_placeholder = line.find(']').unwrap() + 1;
        let end_of_source = line.rfind('"').unwrap() + 1;
        let r1 = locate_pasted_image_reference_around_cursor(line, end_of_placeholder).unwrap();
        assert_eq!(r1.image_index, 1);
        assert_eq!(r1.end_col, end_of_source);
        let r2 = locate_pasted_image_reference_around_cursor(line, end_of_source).unwrap();
        assert_eq!(r1, r2);
    }

    #[test]
    fn parse_pasted_image_paths_classifies_temp_multi_and_too_many() {
        let tmp = Path::new("/tmp/gjc-clip-test");
        let single = "/tmp/gjc-clip-test/clipboard-2026-12-08-123456-abc.png\n";
        assert_eq!(
            parse_pasted_image_paths_with_temp(single, Path::new("/work"), None, tmp),
            Some(PastedImagePathParseResult::Paths {
                paths: vec!["/tmp/gjc-clip-test/clipboard-2026-12-08-123456-abc.png".into()],
                requires_confirmation: false,
            })
        );
        // Single non-temp saved image does NOT auto-attach.
        assert_eq!(parse_pasted_image_paths_with_temp("/work/photo.png", Path::new("/work"), None, tmp), None);
        // Multiple saved images require confirmation.
        assert_eq!(
            parse_pasted_image_paths_with_temp("/work/a.png /work/b.jpg", Path::new("/work"), None, tmp),
            Some(PastedImagePathParseResult::Paths {
                paths: vec!["/work/a.png".into(), "/work/b.jpg".into()],
                requires_confirmation: true,
            })
        );
        // Over MAX_PASTED_IMAGE_COUNT returns TooMany.
        let many = (0..17).map(|i| format!("/work/img{i}.png")).collect::<Vec<_>>().join(" ");
        assert_eq!(
            parse_pasted_image_paths_with_temp(&many, Path::new("/work"), None, tmp),
            Some(PastedImagePathParseResult::TooMany { max_candidates: MAX_PASTED_IMAGE_COUNT })
        );
    }

    #[test]
    fn serialized_clipboard_writes_never_interleave() {
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let barrier = Arc::new(Barrier::new(2));
        let (l1, b1) = (log.clone(), barrier.clone());
        let (l2, b2) = (log.clone(), barrier.clone());
        let t1 = std::thread::spawn(move || {
            b1.wait();
            run_serialized_write(|| {
                l1.lock().unwrap().push("enter-1");
                std::thread::sleep(Duration::from_millis(25));
                l1.lock().unwrap().push("leave-1");
            });
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            run_serialized_write(|| {
                l2.lock().unwrap().push("enter-2");
                std::thread::sleep(Duration::from_millis(25));
                l2.lock().unwrap().push("leave-2");
            });
        });
        t1.join().unwrap();
        t2.join().unwrap();
        let events = log.lock().unwrap().clone();
        assert!(
            events == vec!["enter-1", "leave-1", "enter-2", "leave-2"]
                || events == vec!["enter-2", "leave-2", "enter-1", "leave-1"],
            "overlapping clipboard writes interleaved: {events:?}"
        );
    }

    #[test]
    fn spawn_capture_enforces_timeout() {
        let err = spawn_capture("sleep", &["5"], None, Duration::from_millis(60)).unwrap_err();
        assert!(err.contains("timed out"), "unexpected err: {err}");
    }
}

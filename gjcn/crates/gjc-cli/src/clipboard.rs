//! 클립보드 전송(원본 `utils/clipboard.ts`의 `copyToClipboard`). 전송 방식은 `clipboard.transport`(`auto`·`native`·`osc52`·`ssh`),
//! ssh 호스트는 `clipboard.sshHost`이며 `--clipboard-transport`·`--clipboard-ssh-host`가 이 두 설정을 덮어쓴다.
//!
//! 원본과 다른 점: 원본의 네이티브 경로는 `@gajae-code/natives`(arboard)이고 여기서는 `wl-copy`·`xclip`·`xsel` 중 처음 뜨는 도구를 쓴다
//! (화면 서버가 없는 리눅스에서 원본의 `arboard`가 실패하는 것과 같이 도구가 없으면 "실패"). ssh 읽기(`pasteFromClipboardViaSsh`)는
//! 입력 컨트롤러의 붙여넣기 동작에만 쓰이고 이 구현에는 그 입력 동작이 없어 옮기지 않았다.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gjc_session::{Paths, Settings};

const SSH_OPERATION_TIMEOUT: Duration = Duration::from_millis(5000);
const SSH_CONNECT_TIMEOUT_S: u32 = 3;
/// 보낼 글의 상한(1 MiB).
const CLIPBOARD_TEXT_MAX_BYTES: usize = 1024 * 1024;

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
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// 원본 `validateOutboundClipboardText`: NUL 바이트와 상한 초과를 ssh를 띄우기 전에 거절한다(짝 없는 서로게이트는 `&str`에 있을 수 없다).
fn validate_outbound_text(text: &str) -> Result<(), String> {
    if text.contains('\0') {
        return Err("Clipboard text contains a NUL byte; rejecting.".into());
    }
    if text.len() > CLIPBOARD_TEXT_MAX_BYTES {
        return Err(format!("Clipboard text exceeds the {CLIPBOARD_TEXT_MAX_BYTES}-byte limit (got {}).", text.len()));
    }
    Ok(())
}

/// 원본 `runSshClipboardCommand("pbcopy", text)`: 셸을 거치지 않는 argv로 `ssh -o BatchMode=yes -o ConnectTimeout=3 -- <host> pbcopy`를
/// 띄우고, 쓰기·종료 전체에 5초 제한을 둔다. 실패하면 네이티브·OSC 52로 물러서지 않고 오류를 돌려준다.
fn copy_via_ssh(host: &str, text: &str) -> Result<(), String> {
    validate_outbound_text(text)?;
    if !valid_ssh_host(host) {
        return Err("Invalid clipboard SSH host: must be a non-empty alias with no whitespace, control characters, or leading dash.".into());
    }
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", &format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_S}"), "--", host, "pbcopy"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn ssh for clipboard pbcopy: {e} (host={host})."))?;
    // 파이프가 가득 차 막히지 않도록 쓰기·표준 출력·표준 오류는 각자 스레드가 맡는다.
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
                return Err(format!("Mac clipboard pbcopy timed out after {}ms (host={host}).", SSH_OPERATION_TIMEOUT.as_millis()));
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

/// 원본 `copyToClipboardNative`: Termux가 있으면 `termux-clipboard-set`, 아니면 화면 서버용 도구.
fn copy_native(text: &str) -> bool {
    let pipe = |cmd: &str, args: &[&str]| -> bool {
        let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        child.wait().is_ok_and(|s| s.success())
    };
    if std::env::var_os("TERMUX_VERSION").is_some() && pipe("termux-clipboard-set", &[]) {
        return true;
    }
    [("wl-copy", &[][..]), ("xclip", &["-selection", "clipboard"][..]), ("xsel", &["--clipboard", "--input"][..])].iter().any(|(cmd, args)| pipe(cmd, args))
}

/// 원본 `copyToClipboard`. `emit_osc52`는 터미널에 OSC 52 글을 쓰고 받아들여졌는지 돌려준다.
pub fn copy(paths: &Paths, cwd: &Path, text: &str, emit_osc52: &mut dyn FnMut(&str) -> bool) -> Result<Outcome, String> {
    let (transport, host) = config(paths, cwd);
    let osc52 = |emit: &mut dyn FnMut(&str) -> bool| {
        use base64::Engine;
        emit(&format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text.as_bytes())))
    };
    match transport.as_str() {
        "ssh" => copy_via_ssh(&host, text).map(|()| Outcome::Verified),
        "osc52" => {
            let delivered = osc52(emit_osc52);
            Ok(Outcome::Attempted { transport: "osc52", reason: if delivered { "terminal accepted write; no read-back" } else { "terminal rejected write" }.into() })
        }
        "native" => {
            let delivered = copy_native(text);
            Ok(Outcome::Attempted { transport: "native", reason: if delivered { "native API provides no read-back verification" } else { "native clipboard API failed" }.into() })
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

#[cfg(test)]
mod tests {
    use super::*;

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
}

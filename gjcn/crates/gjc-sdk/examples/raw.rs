//! 살아 있는 세션 호스트에 프레임을 그대로 보내고, 받은 프레임을 그대로 찍는다. 호스트끼리 견줄 때 쓴다.
//!
//! 사용법: raw <cwd> [능력,능력…] < 대본
//! 대본은 한 줄에 하나씩이다.
//! - `{…}`: 그 JSON 프레임을 보낸다.
//! - `wait <ms>`: 그동안 오는 프레임을 받아 찍는다.
//! - `# …`: 그 줄을 그대로 찍는다(구획 표시).
//!
//! 출력은 `< <받은 프레임>` 또는 `> <보낸 프레임>` 줄이다. 첫 줄은 호스트의 인사(`hello …`)다.

use gjc_sdk::{Client, SdkError, discover};
use std::io::BufRead;
use std::time::{Duration, Instant};

fn drain(client: &mut Client, wait: Duration) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        match client.next_text(left) {
            Ok(text) => println!("< {text}"),
            Err(SdkError::Timeout) => return Ok(()),
            Err(e) => return Err(format!("연결이 끊겼습니다: {e}")),
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let cwd = args.next().ok_or("사용법: raw <cwd> [능력,능력…] < 대본")?;
    let caps_arg = args.next().unwrap_or_default();
    let caps: Vec<&str> = caps_arg.split(',').filter(|c| !c.is_empty()).collect();
    let (found, bad) = discover(std::path::Path::new(&cwd));
    let endpoint = found.into_iter().find(|e| e.host_alive()).ok_or_else(|| format!("살아 있는 세션이 없습니다(읽지 못한 endpoint {}개)", bad.len()))?;
    let mut client = Client::connect(&endpoint, &caps, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    println!("hello capabilities={}", client.host_hello().capabilities.join(","));
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            println!("{line}");
        } else if let Some(ms) = line.strip_prefix("wait ") {
            let ms: u64 = ms.trim().parse().map_err(|e| format!("wait 값이 수가 아닙니다: {e}"))?;
            drain(&mut client, Duration::from_millis(ms))?;
        } else {
            let frame: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("대본 줄이 JSON이 아닙니다: {e}: {line}"))?;
            client.send_raw(&frame).map_err(|e| e.to_string())?;
            println!("> {frame}");
        }
    }
    client.close();
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::from(1)
        }
    }
}

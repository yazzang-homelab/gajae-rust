//! 작업 폴더의 세션 하나를 따라가며 받은 항목을 한 줄씩 찍는다. 사용법: follow <cwd> <최대 초>
//! 환경 변수 `FOLLOW_CAPS`(쉼표로 나눈 능력 목록, 기본 `turn_stream`. 빈 값이면 능력 없이 붙는다)와
//! `FOLLOW_DUMP`(프레임 원문을 이 글자 수까지 같이 찍는다)로 호스트가 무엇을 보내는지 살필 수 있다.
//! 세션이 뜰 때까지 기다리고, 호스트가 다시 떠도 같은 세션이면 이어서 따라간다.

use gjc_sdk::follow::{Follower, Item};
use gjc_sdk::{CAP_TURN_STREAM, discover};
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(cwd), Some(secs)) = (args.next().map(PathBuf::from), args.next().and_then(|s| s.parse::<u64>().ok())) else {
        eprintln!("사용법: follow <cwd> <최대 초>");
        return std::process::ExitCode::from(2);
    };
    let deadline = Instant::now() + Duration::from_secs(secs);
    let session = loop {
        if let Some(e) = discover(&cwd).0.into_iter().find(gjc_sdk::Endpoint::host_alive) {
            break e.session_id;
        }
        if Instant::now() >= deadline {
            eprintln!("세션을 찾지 못했습니다");
            return std::process::ExitCode::from(1);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    println!("session {session}");
    let caps = std::env::var("FOLLOW_CAPS").unwrap_or_else(|_| CAP_TURN_STREAM.to_string());
    let caps: Vec<&str> = caps.split(',').filter(|c| !c.is_empty()).collect();
    let dump: usize = std::env::var("FOLLOW_DUMP").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    let raw = |frame: &Value| if dump == 0 { String::new() } else { format!(" {}", frame.to_string().chars().take(dump).collect::<String>()) };
    let mut follower = Follower::new(&cwd, &session, &caps);
    let mut updates = 0u64;
    while Instant::now() < deadline {
        match follower.next(Duration::from_millis(500)) {
            Ok(Some(Item::Ring { cursor, frame })) => println!("ring gen={} seq={} {}{}", cursor.generation, cursor.seq, frame.get("kind").or_else(|| frame.get("name")).and_then(|k| k.as_str()).unwrap_or("?"), raw(&frame)),
            Ok(Some(Item::Stream { frame })) => {
                let kind = frame.get("kind").and_then(|k| k.as_str()).unwrap_or("?").to_string();
                if kind == "message_update" {
                    updates += 1;
                } else {
                    println!("stream {kind} (그 사이 message_update {updates}개){}", raw(&frame));
                    updates = 0;
                }
            }
            Ok(Some(Item::Gap { reason, before, after })) => println!("gap {reason:?} before={before:?} after={after:?}"),
            Ok(Some(Item::Connected { connection_id })) => println!("connected {connection_id}"),
            Ok(Some(Item::CaughtUp)) => println!("caught_up"),
            Ok(Some(Item::Disconnected)) => println!("disconnected"),
            Ok(None) => {}
            Err(e) => {
                println!("error {e}");
                return std::process::ExitCode::from(1);
            }
        }
    }
    std::process::ExitCode::SUCCESS
}

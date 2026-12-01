//! 살아 있는 세션에 조회를 보내고 응답의 구조(키와 크기)를 찍는다. 사용법: query <cwd> <최대 초> <쿼리...>

use gjc_sdk::{Client, discover};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn shape(v: &Value, depth: usize) -> String {
    match v {
        Value::Object(m) if depth > 0 => format!("{{{}}}", m.iter().map(|(k, v)| format!("{k}:{}", shape(v, depth - 1))).collect::<Vec<_>>().join(",")),
        Value::Object(m) => format!("{{{}키}}", m.len()),
        Value::Array(a) => format!("[{}개{}]", a.len(), a.first().map(|f| format!(" {}", shape(f, depth.saturating_sub(1)))).unwrap_or_default()),
        Value::String(s) if s.len() > 24 => format!("str({})", s.len()),
        other => other.to_string(),
    }
}

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(cwd), Some(secs)) = (args.next().map(PathBuf::from), args.next().and_then(|s| s.parse::<u64>().ok())) else {
        eprintln!("사용법: query <cwd> <최대 초> <쿼리...>");
        return std::process::ExitCode::from(2);
    };
    let deadline = Instant::now() + Duration::from_secs(secs);
    let endpoint = loop {
        if let Some(e) = discover(&cwd).0.into_iter().find(gjc_sdk::Endpoint::host_alive) {
            break e;
        }
        if Instant::now() >= deadline {
            eprintln!("세션을 찾지 못했습니다");
            return std::process::ExitCode::from(1);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // 턴이 하나 끝난 뒤의 상태를 보려고 잠시 기다린다.
    std::thread::sleep(Duration::from_secs(secs.min(14)));
    let mut client = match Client::connect(&endpoint, &[], Duration::from_secs(10)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::from(1);
        }
    };
    for query in args {
        let Ok(id) = client.request_query(&query, json!({})) else { break };
        loop {
            match client.next_frame(Duration::from_secs(10)) {
                Ok(f) if f.get("id").and_then(Value::as_str) == Some(id.as_str()) => {
                    println!("{query}: {}", shape(&f, 3));
                    for item in f.pointer("/page/items").and_then(Value::as_array).into_iter().flatten().rev().take(4) {
                        let text = item.to_string();
                        println!("  item: {}", text.chars().take(700).collect::<String>());
                    }
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    println!("{query}: 오류 {e}");
                    break;
                }
            }
        }
    }
    client.close();
    std::process::ExitCode::SUCCESS
}

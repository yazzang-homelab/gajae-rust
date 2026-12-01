//! 제어 명령 하나를 보내고 응답을 출력한다: `control <cwd> <operation> <input JSON> [idempotencyKey]`
//!
//! 예: `control . turn.prompt '{"text":"안녕"}'`, `control . turn.abort '{}'`

use gjc_sdk::{Client, Endpoint, SdkError};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [cwd, operation, input, rest @ ..] = args.as_slice() else {
        return Err("사용법: control <cwd> <operation> <input JSON> [idempotencyKey]".into());
    };
    let input: Value = serde_json::from_str(input)?;
    let (endpoints, _) = gjc_sdk::discover(Path::new(cwd));
    let endpoint = endpoints.into_iter().find(Endpoint::host_alive).ok_or("살아 있는 세션이 없습니다")?;
    let mut client = Client::connect(&endpoint, &[], Duration::from_secs(5))?;
    let started = Instant::now();
    let id = client.request_control(operation, input, rest.first().map(String::as_str))?;
    loop {
        match client.next_frame(Duration::from_secs(30)) {
            Ok(frame) if frame.get("id").and_then(Value::as_str) == Some(id.as_str()) => {
                println!("{:.1}ms {frame}", started.elapsed().as_secs_f64() * 1000.0);
                break;
            }
            Ok(_) => {}
            Err(SdkError::Timeout) => return Err("30초 안에 응답이 없습니다".into()),
            Err(e) => return Err(e.into()),
        }
    }
    client.close();
    Ok(())
}

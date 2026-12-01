//! 브로커에 붙어 세션을 찾고 여는 명령 모음:
//! `broker <agent_dir> status | list [cwd] | endpoint <sessionId> | create <cwd> <idempotencyKey> | close <sessionId> <idempotencyKey> | request <operation> <input JSON> [key] | ensure <gjc 실행 파일>`
//!
//! 브로커가 없으면 `ensure`만 띄운다(나머지는 `GJC_SDK_BROKER_AUTOSTART=0`처럼 붙기만 한다).

use gjc_sdk::broker::{self, BrokerClient, BrokerLauncher, EndpointAuthority, EnsureOptions};
use serde_json::{Value, json};
use std::time::Duration;

const T: Duration = Duration::from_secs(30);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [agent_dir, command, rest @ ..] = args.as_slice() else {
        return Err("사용법: broker <agent_dir> status | list [cwd] | endpoint <id> | create <cwd> <key> | close <id> <key> | request <op> <json> [key] | ensure <gjc>".into());
    };
    let mut options = EnsureOptions::new(agent_dir);
    if command == "ensure" {
        let gjc = rest.first().ok_or("ensure에는 gjc 실행 파일이 필요합니다")?;
        options = options.launcher(BrokerLauncher::gjc(gjc));
        let discovery = broker::ensure_broker(&options)?;
        println!("{discovery:#?}");
        return Ok(());
    }
    let mut client: BrokerClient = broker::connect_broker(&options, T)?;
    let print = |v: &Value| println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    match (command.as_str(), rest) {
        ("status", _) => print(&client.status(T)?),
        ("list", cwd) => {
            let input = cwd.first().map_or_else(|| json!({}), |c| json!({"cwd": c}));
            print(&Value::Array(client.session_list_all(input, T)?));
        }
        ("endpoint", [id]) => println!("{:?}", client.get_endpoint(id, &EndpointAuthority::default(), T)?),
        ("create", [cwd, key]) => print(&client.session_create(json!({"cwd": cwd}), key, T)?),
        ("close", [id, key]) => print(&client.session_close(json!({"sessionId": id}), key, T)?),
        ("request", [op, input, key @ ..]) => print(&client.request(op, serde_json::from_str(input)?, key.first().map(String::as_str), T)?),
        _ => return Err("인자가 맞지 않습니다".into()),
    }
    client.close();
    Ok(())
}

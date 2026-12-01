//! 세션 호스트에 요청 하나를 보내고 걸린 시간과 결과를 찍는다(브리지와 같은 경로 [`Host`]를 쓴다).
//!
//! `probe <cwd> query <조회>`, `probe <cwd> lookup <조회> <input JSON>`(값 하나를 돌려주는 조회), `probe <cwd> control <operation> <input JSON>`.
//! 환경 변수 `PROBE_CAP`으로 찍는 글자 수 한도(기본 700)를 바꾼다. `PROBE_ALL`을 주면 `query`가 모든 항목을 JSON 배열로 찍는다.
//! 출력 한 줄: `<시각> <걸린 ms>ms <ok|err> <내용 앞부분>`.

use gjc_bridge::host::{Host, live_endpoints};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(cwd), Some(kind), Some(name)) = (args.first().map(PathBuf::from), args.get(1), args.get(2)) else {
        eprintln!("사용법: probe <cwd> query <조회> | probe <cwd> lookup <조회> <input JSON> | probe <cwd> control <operation> <input JSON>");
        return ExitCode::from(2);
    };
    let Some(endpoint) = live_endpoints(&cwd).into_iter().next() else {
        eprintln!("살아 있는 세션이 없습니다");
        return ExitCode::FAILURE;
    };
    let host = Host::new(&cwd, &endpoint.session_id);
    let cap: usize = std::env::var("PROBE_CAP").ok().and_then(|n| n.parse().ok()).unwrap_or(700);
    let started = Instant::now();
    let outcome = match kind.as_str() {
        // `PROBE_ALL`을 주면 첫 항목만이 아니라 전부를 JSON 배열로 찍는다.
        "query" if std::env::var_os("PROBE_ALL").is_some() => host.query(name).map(|items| serde_json::Value::Array(items).to_string()),
        "query" => host.query(name).map(|items| format!("{}개 {}", items.len(), items.first().map(ToString::to_string).unwrap_or_default())),
        "lookup" => match serde_json::from_str(args.get(3).map_or("{}", String::as_str)) {
            Ok(input) => host.lookup(name, input).map(|v| v.to_string()),
            Err(e) => {
                eprintln!("input JSON: {e}");
                return ExitCode::from(2);
            }
        },
        "control" => {
            let input = match serde_json::from_str(args.get(3).map_or("{}", String::as_str)) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("input JSON: {e}");
                    return ExitCode::from(2);
                }
            };
            host.control(name, input, None).map(|v| v.to_string())
        }
        other => {
            eprintln!("모르는 종류: {other}");
            return ExitCode::from(2);
        }
    };
    let ms = started.elapsed().as_millis();
    let now = jiff::Zoned::now().strftime("%H:%M:%S");
    match outcome {
        Ok(text) => println!("{now} {ms}ms ok {}", text.chars().take(cap).collect::<String>()),
        Err(e) => println!("{now} {ms}ms err {e}"),
    }
    ExitCode::SUCCESS
}

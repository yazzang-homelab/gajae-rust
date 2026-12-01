//! 원본과의 상호 운용 확인용 도구(parity/sdk_state_probe.py가 부른다).
//!
//!   sdk_state_probe list <agent-dir>                        색인을 잠금 없이 읽어 공개 세션 행을 JSON으로 낸다
//!   sdk_state_probe append <agent-dir> <접두> <개수> <스레드>   동시에 등록 이벤트를 덧붙인다(세션 id: <접두>-<스레드>-<번호>)
//!   sdk_state_probe hold <agent-dir> <밀리초>                색인 잠금을 쥐고 그 시각을 적은 뒤 놓는다
//!   sdk_state_probe lock-append <agent-dir> <접두>            잠금을 기다려 이벤트 하나를 덧붙이고 시각을 적는다
//!   sdk_state_probe register <agent-dir> <세션> <pid> <incarnation>  다른 프로세스를 호스트로 등록한다(살아 있는 행 시험용)
//!   sdk_state_probe diagnose <agent-dir>                    색인 진단을 JSON으로 낸다

use std::path::Path;

use gjc_sdk_state::file_lock::{FileLockOptions, acquire};
use gjc_sdk_state::host_identity::broker_lock_host_identity;
use gjc_sdk_state::index::{Event, SessionIndex, log_file, read_sessions_readonly, scan};
use gjc_sdk_state::now_ms;
use serde_json::{Value, json};

fn registration(session: &str, pid: u64, cwd: &str) -> Event {
    let mut e = Event::new();
    e.insert("type".into(), json!("host_registered"));
    e.insert("sessionId".into(), json!(session));
    e.insert("locator".into(), json!({"cwd": cwd, "worktreeRoot": null, "stateRoot": format!("{cwd}/.gjc/state")}));
    e.insert("endpointGeneration".into(), json!(1));
    e.insert("pid".into(), json!(pid));
    e
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (command, agent) = (args.get(1).map(String::as_str).unwrap_or(""), Path::new(args.get(2).map(String::as_str).unwrap_or("")));
    match command {
        "list" => {
            let (diagnosis, list) = read_sessions_readonly(agent, now_ms()).unwrap_or_else(|e| panic!("{e}"));
            let rows: Vec<Value> = list.sessions.iter().map(|s| s.to_value()).collect();
            println!("{}", json!({"status": diagnosis.status.as_str(), "indexSeq": list.index_seq, "sessions": rows}));
        }
        "append" => {
            let (prefix, count, threads): (String, usize, usize) = (args[3].clone(), args[4].parse().unwrap(), args[5].parse().unwrap());
            let start = std::time::Instant::now();
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    let (agent, prefix) = (agent.to_path_buf(), prefix.clone());
                    std::thread::spawn(move || {
                        let mut index = SessionIndex::new(&agent).unwrap_or_else(|e| panic!("{e}"));
                        for i in 0..count / threads {
                            index.append(registration(&format!("{prefix}-{t}-{i}"), std::process::id() as u64, "/tmp/s1-probe")).unwrap_or_else(|e| panic!("append: {e}"));
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            println!("{}", json!({"appended": count / threads * threads, "elapsedMs": start.elapsed().as_millis() as u64}));
        }
        "hold" => {
            let ms: u64 = args[3].parse().unwrap();
            let host = broker_lock_host_identity(agent).unwrap_or_else(|e| panic!("{e}"));
            let guard = acquire(&log_file(agent), &FileLockOptions::session_index(&host)).unwrap_or_else(|e| panic!("{e}"));
            println!("{}", json!({"event": "held", "at": now_ms()}));
            std::thread::sleep(std::time::Duration::from_millis(ms));
            guard.release().unwrap_or_else(|e| panic!("{e}"));
            println!("{}", json!({"event": "released", "at": now_ms()}));
        }
        "lock-append" => {
            let mut index = SessionIndex::new(agent).unwrap_or_else(|e| panic!("{e}"));
            println!("{}", json!({"event": "start", "at": now_ms()}));
            index.append(registration(&format!("{}-lock", args[3]), std::process::id() as u64, "/tmp/s1-probe")).unwrap_or_else(|e| panic!("{e}"));
            println!("{}", json!({"event": "appended", "at": now_ms()}));
        }
        "register" => {
            let mut index = SessionIndex::new(agent).unwrap_or_else(|e| panic!("{e}"));
            let mut e = registration(&args[3], args[4].parse().unwrap(), "/tmp/s1-probe");
            e.insert("processIncarnation".into(), json!(args[5]));
            e.insert("hostIncarnation".into(), json!(args[5]));
            let done = index.append(e).unwrap_or_else(|e| panic!("{e}"));
            println!("{}", json!({"indexSeq": done["indexSeq"]}));
        }
        "diagnose" => {
            let s = scan(agent).ok().expect("scan");
            println!("{}", json!({"status": s.diagnosis.status.as_str(), "validPrefixSeq": s.diagnosis.valid_prefix_seq, "snapshotSeq": s.diagnosis.snapshot_seq, "reason": s.diagnosis.reason, "logEvents": s.valid_log_events.len()}));
        }
        _ => {
            eprintln!("usage: list|append|hold|lock-append|diagnose <agent-dir> ...");
            std::process::exit(2);
        }
    }
}

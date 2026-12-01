//! 브로커 수명 주기 비교 시험: `broker_lifecycle <gjc 실행 파일> <agent 폴더> <작업 폴더> <packageGeneration> [모델]`
//!
//! 원본 브로커와 재구현 브로커에 같은 순서로 `session.create` → 같은 키 재요청 → 같은 키 다른 입력 → lookup →
//! 호스트에 직접 `session.fork` → `session.close` → 닫은 뒤 `session.resume`(저장된 대화록) → 같은 키 재요청을 보내고
//! `PASS|FAIL|INFO <이름>` 줄을 낸다. 두 출력에서 PASS/FAIL 줄이 같아야 한다.
//! 모델이 필요한 호스트(재구현)는 agent 폴더에 models.yml이 있어야 하고 `모델`(예 mock/m)을 준다.
//! 브로커는 이 시험이 띄우고(`ensure_broker`) 끝에 `shutdown`한다.

use gjc_sdk::Client;
use gjc_sdk::SdkError;
use gjc_sdk::broker::{self, BrokerLauncher, EndpointAuthority, EnsureOptions};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

const T: Duration = Duration::from_secs(60);

fn check(name: &str, ok: bool, detail: impl FnOnce() -> String) {
    if ok {
        println!("PASS {name}");
    } else {
        println!("FAIL {name} — {}", detail());
    }
}

fn code(e: &SdkError) -> String {
    e.code().map_or_else(|| format!("{e}"), str::to_string)
}

/// agent 폴더 아래 관리 세션 폴더에서 이 세션 id의 대화록을 찾는다.
fn transcript(agent: &Path, id: &str) -> Option<PathBuf> {
    for dir in std::fs::read_dir(agent.join("sessions")).ok()?.flatten() {
        for file in std::fs::read_dir(dir.path()).ok()?.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            if name.ends_with(&format!("_{id}.jsonl")) {
                return Some(file.path());
            }
        }
    }
    None
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [gjc, agent, work, generation, rest @ ..] = args.as_slice() else {
        return Err("사용법: broker_lifecycle <gjc> <agent 폴더> <작업 폴더> <packageGeneration> [모델]".into());
    };
    std::fs::create_dir_all(work)?;
    let options = EnsureOptions::new(agent).launcher(BrokerLauncher::gjc(gjc)).expected_generation(generation);
    broker::ensure_broker(&options)?;
    let mut bc = broker::connect_broker(&options, T)?;
    let mut input = json!({"cwd": work});
    if let Some(model) = rest.first() {
        input["modelId"] = json!(model);
    }

    let created = bc.session_create(input.clone(), "lc-create-1", T);
    check("create", created.as_ref().is_ok_and(|v| v["sessionId"].is_string() && v["endpoint"]["url"].is_string()), || format!("{created:?}"));
    let Ok(created) = created else {
        let _ = bc.shutdown(T);
        return Ok(());
    };
    let id = created["sessionId"].as_str().unwrap_or_default().to_string();

    let replay = bc.session_create(input.clone(), "lc-create-1", T);
    check("같은 키·같은 입력은 같은 결과", replay.as_ref().is_ok_and(|v| *v == created), || format!("{replay:?}"));

    let mut other = input.clone();
    other["modelId"] = json!("lifecycle/other-model");
    let conflict = bc.session_create(other, "lc-create-1", T);
    println!("INFO 같은 키·다른 입력 → {}", conflict.as_ref().err().map_or_else(|| "수락됨".to_string(), code));
    check("같은 키·다른 입력은 거절", conflict.is_err(), || format!("{conflict:?}"));

    let looked = bc.session_lookup("session.create", input.clone(), "lc-create-1", T);
    check("lookup이 같은 세션을 읽는다", looked.as_ref().is_ok_and(|v| v["sessionId"] == created["sessionId"]), || format!("{looked:?}"));
    let missing = bc.session_lookup("session.create", input.clone(), "lc-never-used", T);
    println!("INFO 없는 키 lookup → {}", missing.as_ref().err().map_or_else(|| "찾음".to_string(), code));
    check("없는 키 lookup은 거절", missing.is_err(), || format!("{missing:?}"));

    // 호스트에 직접 보낸 수명 연산은 거절돼야 한다(브로커 수명 서비스로만 들어간다).
    let rows = bc.session_list_all(json!({"cwd": work}), T).unwrap_or_default();
    let authority = rows.iter().find(|r| r["sessionId"] == created["sessionId"]).map(EndpointAuthority::from_row).unwrap_or_default();
    let endpoint = bc.get_endpoint(&id, &authority, T);
    match endpoint.map(|e| Client::connect(&e, &[], T)) {
        Ok(Ok(mut host)) => {
            let fork = host.control("session.fork", json!({}), None, T);
            println!("INFO 호스트에 직접 fork → {}", fork.as_ref().err().map_or_else(|| "수락됨".to_string(), code));
            check("호스트에 직접 보낸 fork는 거절", fork.is_err(), || format!("{fork:?}"));
            host.close();
        }
        other => check("호스트에 붙는다", false, || format!("{:?}", other.map(|o| o.err()))),
    }

    let closed = bc.session_close(json!({"sessionId": id}), "lc-close-1", T);
    check("close", closed.as_ref().is_ok_and(|v| v["sessionId"] == created["sessionId"]), || format!("{closed:?}"));
    let closed_again = bc.session_close(json!({"sessionId": id}), "lc-close-1", T);
    check("같은 키 close는 같은 결과", closed_again.as_ref().is_ok_and(|v| closed.as_ref().is_ok_and(|c| c == v)), || format!("{closed_again:?}"));

    // 닫은 세션을 저장된 대화록으로 이어받는다.
    match transcript(Path::new(agent), &id) {
        None => check("닫은 세션의 대화록이 있다", false, String::new),
        Some(path) => {
            let mut resume = json!({"sessionId": id, "sessionPath": path, "cwd": work});
            if let Some(model) = rest.first() {
                resume["modelId"] = json!(model);
            }
            let resumed = bc.session_resume(resume.clone(), "lc-resume-1", T);
            check("close 뒤 resume", resumed.as_ref().is_ok_and(|v| v["sessionId"] == created["sessionId"] && v["endpoint"]["url"].is_string()), || format!("{resumed:?}"));
            let again = bc.session_resume(resume.clone(), "lc-resume-1", T);
            check("같은 키 resume은 같은 결과", again.as_ref().is_ok_and(|v| resumed.as_ref().is_ok_and(|r| r == v)), || format!("{again:?}"));
            let live = bc.session_resume(resume, "lc-resume-2", T);
            println!("INFO 이미 살아 있는 세션 resume → {}", live.as_ref().err().map_or_else(|| "같은 세션".to_string(), code));
            if resumed.is_ok() {
                let closed = bc.session_close(json!({"sessionId": id}), "lc-close-2", T);
                check("resume한 세션 close", closed.is_ok(), || format!("{closed:?}"));
            }
        }
    }

    let down = bc.shutdown(T);
    check("shutdown", down.as_ref().is_ok_and(|v| v["accepted"] == json!(true)), || format!("{down:?}"));
    Ok(())
}

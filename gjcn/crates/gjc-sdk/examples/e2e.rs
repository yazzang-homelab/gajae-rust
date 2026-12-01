//! 종단 시험: 실제 호스트(원본 TUI 호스트 또는 재구현 호스트)와 브로커(원본)에 gjc-sdk로 붙어 본다.
//!
//! 사용법: `e2e <orig|rust> <cwd> <agent_dir> <브로커를 가진 gjc 실행 파일>` — 보통 `parity/sdk_client_e2e.py`가 호스트를 띄우고 부른다.
//! 출력 한 줄마다 `PASS|FAIL 이름`, 두 호스트가 같아야 하는 값은 `INFO 이름 값`. 실패가 있으면 종료 코드 1.
//!
//! - 브로커(둘 다): 발견 파일 읽기, 접속, 상태, 세션 찾기·endpoint 받기, 오류 코드, 브로커 띄우기(`ensure_broker`)와 멈추기. 브로커는 `orig`에서는 호스트가
//!   띄운 것이고 `rust`에서는 하네스가 마지막 인자의 실행 파일로 띄운 것이다. 환경 변수 `SDKC_BROKER_GENERATION`(기본 `0.20.0`)은 그 브로커가 게시해야 할
//!   `packageGeneration`이고, `SDKC_BROKER_LIFECYCLE=0`이면 생명주기 연산(`session.create`/`close`)을 시험하지 않는다(그 연산이 없는 브로커용).
//! - 이미지(둘 다): 한 조각·여러 조각 올리기, 여러 장 한 배치, 올린 이미지로 프롬프트, 쓴 것 다시 쓰기, discard, 해시 불일치, 순서 어긋남, 조각 상한,
//!   시작 입력 검사, 끝나지 않은 업로드, 클라이언트 쪽 사전 검사.

use gjc_sdk::broker::{self, BrokerClient, BrokerLauncher, EndpointAuthority, EnsureOptions};
use gjc_sdk::image::{ImageError, MAX_CHUNK_BYTES, MAX_STAGED_IMAGES};
use gjc_sdk::{Client, Endpoint, SdkError};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(15);

struct Report {
    pass: usize,
    fail: usize,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl FnOnce() -> String) {
        if ok {
            self.pass += 1;
            println!("PASS {name}");
        } else {
            self.fail += 1;
            println!("FAIL {name} — {}", detail());
        }
    }
}

fn info(name: &str, value: impl std::fmt::Display) {
    println!("INFO {name} {value}");
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in bytes {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// 압축 없이(저장 블록) 만든 RGB PNG. `noisy`면 내용이 반복되지 않는다.
fn png(width: u32, height: u32, noisy: bool) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut seed = 0x1234_5678u32;
    for y in 0..height {
        raw.push(0);
        for x in 0..width {
            if noisy {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                raw.extend_from_slice(&seed.to_be_bytes()[..3]);
            } else {
                raw.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128]);
            }
        }
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    while let Some(block) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        z.extend_from_slice(&(block.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        z.extend_from_slice(block);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let mut crc_in = kind.to_vec();
        crc_in.extend_from_slice(body);
        out.extend_from_slice(&crc_in);
        out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

fn brief(e: &SdkError) -> String {
    match e {
        SdkError::Rejected { code, message } => format!("Rejected {code}: {message}"),
        other => format!("{other}"),
    }
}

fn brief_image(e: &ImageError) -> String {
    match e {
        ImageError::Host(inner) => brief(inner),
        other => format!("{other}"),
    }
}

fn rejected_code(e: &SdkError) -> Option<&str> {
    e.code()
}

/// 이벤트 프레임 중 `kind`가 `want`인 것이 올 때까지 읽는다(응답을 기다리며 쌓아 둔 이벤트도 여기서 나온다).
fn wait_event(client: &mut Client, want: &str, limit: Duration) -> Option<Value> {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match client.next_frame(left) {
            Ok(f) if f.get("kind").and_then(Value::as_str) == Some(want) => return Some(f),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

fn live_endpoint(cwd: &Path) -> Option<Endpoint> {
    gjc_sdk::discover(cwd).0.into_iter().find(Endpoint::host_alive)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [_mode, cwd, agent_dir, rest @ ..] = args.as_slice() else {
        eprintln!("사용법: e2e <orig|rust> <cwd> <agent_dir> <브로커를 가진 gjc 실행 파일>");
        std::process::exit(2);
    };
    let (cwd, agent_dir) = (PathBuf::from(cwd), PathBuf::from(agent_dir));
    let mut r = Report { pass: 0, fail: 0 };
    let Some(broker_bin) = rest.first() else {
        eprintln!("사용법: e2e <orig|rust> <cwd> <agent_dir> <브로커를 가진 gjc 실행 파일>");
        std::process::exit(2);
    };
    let generation = std::env::var("SDKC_BROKER_GENERATION").unwrap_or_else(|_| "0.20.0".into());
    let lifecycle = std::env::var("SDKC_BROKER_LIFECYCLE").map_or(true, |v| v != "0");

    // ── 브로커 ────────────────────────────────────────────────────────────────
    let mut host_client: Option<Client> = None;
    {
        let discovery = broker::read_broker_discovery(&agent_dir, broker::HEARTBEAT_TTL).unwrap_or(None);
        r.check("BROKER 발견 파일을 읽는다", discovery.is_some(), || "broker.json이 유효하지 않음".into());
        if let Some(discovery) = discovery {
            r.check("BROKER 발견 파일 필드", discovery.package_generation == generation && discovery.port > 0 && discovery.token.len() == 64 && discovery.heartbeat_at > 0, || format!("{discovery:?}"));
            match BrokerClient::connect(&discovery, T) {
                Err(e) => r.check("BROKER 접속", false, || e.to_string()),
                Ok(mut bc) => {
                    r.check("BROKER 접속", true, String::new);
                    let status = bc.status(T);
                    r.check("BROKER status 응답", status.as_ref().is_ok_and(|s| s.get("capabilities").is_some()), || format!("{status:?}"));
                    let listed = bc.session_list_all(json!({"cwd": cwd.to_string_lossy()}), T);
                    let sessions = listed.as_ref().map(|v| v.len()).unwrap_or(0);
                    r.check("BROKER session.list가 세션을 찾는다", sessions >= 1, || format!("{listed:?}"));
                    let session_id = listed.ok().and_then(|v| v.into_iter().find(|s| s.get("live").and_then(Value::as_bool) == Some(true))).and_then(|s| s.get("sessionId").and_then(Value::as_str).map(str::to_string));
                    r.check("BROKER 살아 있는 세션 행에 sessionId", session_id.is_some(), String::new);
                    if let Some(id) = session_id {
                        let direct = live_endpoint(&cwd);
                        match bc.get_endpoint(&id, &EndpointAuthority::default(), T) {
                            Err(e) => r.check("BROKER get_endpoint", false, || brief(&e)),
                            Ok(ep) => r.check("BROKER get_endpoint가 endpoint 파일과 같다", direct.as_ref() == Some(&ep), || format!("{ep:?} vs {direct:?}")),
                        }
                        let wrong = EndpointAuthority { generation: Some(999_999), incarnation: None };
                        let stale = bc.get_endpoint(&id, &wrong, T);
                        r.check("BROKER 다른 endpointGeneration은 endpoint_stale", stale.as_ref().err().and_then(rejected_code) == Some("endpoint_stale"), || format!("{stale:?}"));
                        let opts = EnsureOptions::new(&agent_dir);
                        match broker::connect_session(&opts, &id, &[], T) {
                            Err(e) => r.check("BROKER connect_session", false, || brief(&e)),
                            Ok(client) => {
                                r.check("BROKER connect_session으로 호스트에 붙는다", !client.host_hello().connection_id.is_empty(), String::new);
                                host_client = Some(client);
                            }
                        }
                    }
                    let gone = bc.get_endpoint("no-such-session", &EndpointAuthority::default(), T);
                    r.check("BROKER 모르는 세션은 resource_gone", gone.as_ref().err().and_then(rejected_code) == Some("resource_gone"), || format!("{gone:?}"));
                    let bad = bc.get_endpoint("../x", &EndpointAuthority::default(), T);
                    r.check("BROKER 안전하지 않은 sessionId는 invalid_input", bad.as_ref().err().and_then(rejected_code) == Some("invalid_input"), || format!("{bad:?}"));
                    let unknown = bc.request("no.such", json!({}), None, T);
                    r.check("BROKER 모르는 연산은 unknown_operation", unknown.as_ref().err().and_then(rejected_code) == Some("unknown_operation"), || format!("{unknown:?}"));
                    let cursor = bc.session_list(json!({"cursor": "bogus"}), T);
                    r.check("BROKER 잘못된 cursor는 invalid_input", cursor.as_ref().err().and_then(rejected_code) == Some("invalid_input"), || format!("{cursor:?}"));
                    let huge = bc.request("session.list", json!({"pad": "x".repeat(broker::MAX_FRAME_BYTES)}), None, T);
                    r.check("BROKER 4 MiB 넘는 프레임은 보내지 않고 payload_too_large", huge.as_ref().err().and_then(rejected_code) == Some("payload_too_large"), || format!("{huge:?}"));
                    let again = bc.status(T);
                    r.check("BROKER 사전 거절 뒤에도 연결이 산다", again.is_ok(), || format!("{again:?}"));
                    bc.close();
                }
            }
        }
        // 브로커 띄우기: 새 agent 폴더에서 원본 gjc로 띄우고, 붙고, 멈춘다.
        {
            let gjc = broker_bin;
            let fresh = std::env::temp_dir().join(format!("sdk-e2e-ensure-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&fresh);
            std::fs::create_dir_all(&fresh).unwrap();
            let none = broker::ensure_broker(&EnsureOptions::new(&fresh));
            r.check("BROKER 런처가 없으면 broker_unavailable", none.as_ref().err().and_then(rejected_code) == Some("broker_unavailable"), || format!("{none:?}"));
            let started = Instant::now();
            let ensured = broker::ensure_broker(&EnsureOptions::new(&fresh).launcher(BrokerLauncher::gjc(gjc)).expected_generation(&generation));
            match &ensured {
                Err(e) => r.check("BROKER ensure_broker가 브로커를 띄운다", false, || brief(e)),
                Ok(d) => {
                    r.check("BROKER ensure_broker가 브로커를 띄운다", true, String::new);
                    // 시간은 실행마다 달라 견주지 않는다(`INFO`가 아닌 줄).
                    println!("TIME BROKER 시동 걸린 시간 ms {}", started.elapsed().as_millis());
                    let second = broker::ensure_broker(&EnsureOptions::new(&fresh));
                    r.check("BROKER 두 번째 ensure는 같은 브로커에 붙는다", second.as_ref().is_ok_and(|s| s.pid == d.pid), || format!("{second:?}"));
                    let mismatch = broker::ensure_broker(&EnsureOptions::new(&fresh).expected_generation("9.9.9"));
                    r.check("BROKER 세대가 다르면 쓰지 않는다(런처 없이는 broker_unavailable)", mismatch.as_ref().err().and_then(rejected_code) == Some("broker_unavailable"), || format!("{mismatch:?}"));
                    match BrokerClient::connect(d, T) {
                        Err(e) => r.check("BROKER 띄운 브로커에 접속", false, || brief(&e)),
                        Ok(mut bc) => {
                            let empty = bc.session_list_all(json!({}), T);
                            r.check("BROKER 새 브로커의 session.list는 비어 있다", empty.as_ref().is_ok_and(Vec::is_empty), || format!("{empty:?}"));
                            // 세션 열기: create → 같은 키로 다시 → lookup → 목록 → endpoint → 호스트 접속 → close.
                            if lifecycle {
                            let work = fresh.join("work");
                            std::fs::create_dir_all(&work).unwrap();
                            let mut input = json!({"cwd": work.to_string_lossy()});
                            // 모델 없이는 못 뜨는 호스트(재구현)를 위해: 이 환경 변수가 있으면 호스트 모델을 지정하고 agent 폴더의 models.yml을 새 브로커 폴더에 옮긴다.
                            if let Ok(model) = std::env::var("SDKC_BROKER_MODEL") {
                                input["modelId"] = json!(model);
                                if let Ok(agent) = std::env::var("GJC_CODING_AGENT_DIR") {
                                    let _ = std::fs::copy(std::path::Path::new(&agent).join("models.yml"), fresh.join("models.yml"));
                                }
                            }
                            let created = bc.session_create(input.clone(), "e2e-create-1", Duration::from_secs(60));
                            r.check("BROKER session.create", created.as_ref().is_ok_and(|v| v["sessionId"].is_string() && v["endpoint"]["url"].is_string()), || format!("{created:?}"));
                            if let Ok(created) = created {
                                let id = created["sessionId"].as_str().unwrap_or_default().to_string();
                                let replay = bc.session_create(input.clone(), "e2e-create-1", Duration::from_secs(60));
                                r.check("BROKER 같은 키로 다시 create하면 같은 세션", replay.as_ref().is_ok_and(|v| v["sessionId"] == created["sessionId"]), || format!("{replay:?}"));
                                let looked = bc.session_lookup("session.create", input.clone(), "e2e-create-1", T);
                                r.check("BROKER session.lookup이 같은 세션을 읽는다", looked.as_ref().is_ok_and(|v| v["sessionId"] == created["sessionId"]), || format!("{looked:?}"));
                                let rows = bc.session_list_all(json!({"cwd": work.to_string_lossy()}), T).unwrap_or_default();
                                let row = rows.iter().find(|row| row["sessionId"] == created["sessionId"]);
                                r.check("BROKER 만든 세션이 목록에 live로 보인다", row.is_some_and(|row| row["live"] == json!(true)), || format!("{rows:?}"));
                                let authority = row.map(EndpointAuthority::from_row).unwrap_or_default();
                                r.check("BROKER 행에서 endpoint 신원을 뽑는다", authority.generation.is_some() && authority.incarnation.as_ref().is_some_and(|i| i.len() == 64), || format!("{authority:?}"));
                                let ep = bc.get_endpoint(&id, &authority, T);
                                r.check("BROKER 신원을 주고 get_endpoint", ep.as_ref().is_ok_and(|e| e.session_id == id), || format!("{ep:?}"));
                                let from_create = Endpoint::from_value(&created["endpoint"]);
                                r.check("BROKER create 결과의 endpoint도 읽힌다", from_create.as_ref().is_ok_and(|e| Some(e) == ep.as_ref().ok()), || format!("{from_create:?}"));
                                match ep.map(|e| Client::connect(&e, &[], T)) {
                                    Ok(Ok(host)) => {
                                        r.check("BROKER create한 세션 호스트에 붙는다", !host.host_hello().connection_id.is_empty(), String::new);
                                        host.close();
                                    }
                                    other => r.check("BROKER create한 세션 호스트에 붙는다", false, || format!("{:?}", other.map(|o| o.err()))),
                                }
                                let closed = bc.session_close(json!({"sessionId": id}), "e2e-close-1", Duration::from_secs(60));
                                r.check("BROKER session.close", closed.as_ref().is_ok_and(|v| v["sessionId"] == created["sessionId"]), || format!("{closed:?}"));
                            }
                            }
                            let down = bc.shutdown(T);
                            r.check("BROKER shutdown이 accepted", down.as_ref().is_ok_and(|v| v["accepted"] == json!(true)), || format!("{down:?}"));
                        }
                    }
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < deadline && gjc_sdk::broker::process_incarnation(d.pid).is_some_and(|i| i == d.incarnation) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    r.check("BROKER shutdown 뒤 프로세스가 끝난다", gjc_sdk::broker::process_incarnation(d.pid).is_none_or(|i| i != d.incarnation), || "아직 살아 있음".into());
                }
            }
            let _ = std::fs::remove_dir_all(&fresh);
        }
    }

    // ── 이미지 ────────────────────────────────────────────────────────────────
    let mut c = match host_client {
        Some(c) => c,
        None => match live_endpoint(&cwd).map(|ep| Client::connect(&ep, &[], T)) {
            Some(Ok(c)) => c,
            other => {
                r.check("호스트에 붙는다", false, || format!("{:?}", other.map(|o| o.err())));
                println!("SUMMARY pass={} fail={}", r.pass, r.fail);
                std::process::exit(1);
            }
        },
    };
    r.check("호스트에 붙는다", !c.host_hello().connection_id.is_empty(), String::new);

    let small = png(24, 16, false);
    let big = png(200, 200, true);
    r.check("시험 그림이 조각 둘 이상이다", big.len() > MAX_CHUNK_BYTES, || format!("{}", big.len()));

    match c.upload_image(&small, None, None, T) {
        Ok(img) => {
            r.check("작은 그림(한 조각) 올리기", img.mime == "image/png" && img.byte_length == small.len() && !img.id.is_empty(), || format!("{img:?}"));
            let prompt = c.prompt_staged("이 그림 봐", std::slice::from_ref(&img), Some("e2e-1"), T);
            r.check("올린 그림으로 프롬프트가 받아진다", prompt.is_ok(), || format!("{prompt:?}"));
            r.check("턴이 끝난다", wait_event(&mut c, "agent_end", Duration::from_secs(30)).is_some(), || "agent_end가 안 옴".into());
            let reuse = c.prompt_staged("또", std::slice::from_ref(&img), None, T);
            info("쓴 업로드 다시 쓰기", reuse.as_ref().map_or_else(brief, |_| "받아짐".into()));
            r.check("쓴 업로드는 image_upload_unavailable", reuse.as_ref().err().and_then(rejected_code) == Some("image_upload_unavailable"), || format!("{reuse:?}"));
        }
        Err(e) => r.check("작은 그림(한 조각) 올리기", false, || brief_image(&e)),
    }
    match c.upload_image(&big, Some("image/png"), Some("batch-big"), T) {
        Ok(img) => {
            r.check("큰 그림(여러 조각) 올리기", img.byte_length == big.len(), || format!("{img:?}"));
            let prompt = c.prompt_staged("큰 그림", std::slice::from_ref(&img), Some("e2e-2"), T);
            r.check("큰 그림 프롬프트가 받아진다", prompt.is_ok(), || format!("{prompt:?}"));
            r.check("큰 그림 턴이 끝난다", wait_event(&mut c, "agent_end", Duration::from_secs(30)).is_some(), || "agent_end가 안 옴".into());
        }
        Err(e) => r.check("큰 그림(여러 조각) 올리기", false, || brief_image(&e)),
    }
    // 경계: IEND 뒤에 0을 채워 정확히 조각 크기(조각 하나)와 1바이트 더 큰 크기(조각 둘)로 만든 그림. 둘 다 호스트가 받는지 견준다.
    for (label, size) in [("조각 크기 딱 맞는 그림", MAX_CHUNK_BYTES), ("조각 크기보다 1바이트 큰 그림", MAX_CHUNK_BYTES + 1)] {
        let mut padded = png(10, 10, false);
        padded.resize(size, 0);
        let sent = c.upload_image(&padded, Some("image/png"), None, T);
        info(label, sent.as_ref().map_or_else(brief_image, |s| format!("받아짐 {}바이트", s.byte_length)));
        r.check(label, sent.as_ref().is_ok_and(|s| s.byte_length == size), || format!("{:?}", sent.as_ref().err().map(brief_image)));
        if let Ok(s) = sent {
            let _ = c.discard_image(&s.id, T);
        }
    }

    match c.upload_images(&[small.as_slice(), big.as_slice(), small.as_slice()], None, T) {
        Ok(staged) => {
            r.check("세 장을 한 배치로 올린다", staged.len() == 3 && staged.iter().map(|s| &s.id).collect::<std::collections::HashSet<_>>().len() == 3, || format!("{staged:?}"));
            let prompt = c.prompt_staged("세 장", &staged, Some("e2e-3"), T);
            r.check("세 장 프롬프트가 받아진다", prompt.is_ok(), || format!("{prompt:?}"));
            r.check("세 장 턴이 끝난다", wait_event(&mut c, "agent_end", Duration::from_secs(30)).is_some(), || "agent_end가 안 옴".into());
        }
        Err(e) => r.check("세 장을 한 배치로 올린다", false, || brief_image(&e)),
    }
    // 올린 것을 버리고 쓰기.
    if let Ok(img) = c.upload_image(&small, None, None, T) {
        let first = c.discard_image(&img.id, T);
        r.check("discard가 받아진다", first.is_ok(), || format!("{first:?}"));
        let second = c.discard_image(&img.id, T);
        info("discard 두 번째", second.as_ref().map_or_else(brief, |()| "받아짐".into()));
        r.check("이미 버린 것의 discard는 resource_gone", second.as_ref().err().and_then(rejected_code) == Some("resource_gone"), || format!("{second:?}"));
        let used = c.prompt_staged("버린 것", std::slice::from_ref(&img), None, T);
        info("버린 업로드로 프롬프트", used.as_ref().map_or_else(brief, |_| "받아짐".into()));
        r.check("버린 업로드는 image_upload_unavailable", used.as_ref().err().and_then(rejected_code) == Some("image_upload_unavailable"), || format!("{used:?}"));
    }
    // 호스트가 거절하는 경우(클라이언트 API를 우회한 원시 요청).
    let raw = |c: &mut Client, op: &str, input: Value| c.control(op, input, None, T).map_or_else(|e| brief(&e), |v| format!("받아짐 {v}"));
    let sha_bad = c.control("turn.image.begin", json!({"mimeType": "image/png", "byteLength": small.len(), "sha256": "0".repeat(64)}), None, T);
    if let Some(id) = sha_bad.ok().and_then(|v| v["id"].as_str().map(str::to_string)) {
        for (n, chunk) in small.chunks(MAX_CHUNK_BYTES).enumerate() {
            let _ = c.control("turn.image.append", json!({"id": id, "sequence": n, "data": base64_std(chunk)}), None, T);
        }
        let done = raw(&mut c, "turn.image.finish", json!({"id": id}));
        info("sha256 불일치 finish", &done);
        let _ = c.discard_image(&id, T);
        r.check("sha256 불일치는 invalid_input", done.contains("invalid_input") && done.contains("digest mismatch"), || done.clone());
    }
    if let Ok(begun) = c.control("turn.image.begin", json!({"mimeType": "image/png", "byteLength": big.len(), "sha256": "a".repeat(64)}), None, T) {
        let id = begun["id"].as_str().unwrap_or_default().to_string();
        let over = raw(&mut c, "turn.image.append", json!({"id": id, "sequence": 0, "data": base64_std(&big[..MAX_CHUNK_BYTES + 3])}));
        info("조각 상한 초과", &over);
        r.check("96 KiB를 넘는 조각은 invalid_input", over.contains("invalid_input"), || over.clone());
        let skip = raw(&mut c, "turn.image.append", json!({"id": id, "sequence": 3, "data": "AAAA"}));
        info("순서 어긋남", &skip);
        r.check("순서가 어긋난 조각은 invalid_input", skip.contains("invalid_input") && skip.contains("out of order"), || skip.clone());
        let early = raw(&mut c, "turn.image.finish", json!({"id": id}));
        info("덜 올린 finish", &early);
        r.check("덜 올린 finish는 invalid_input", early.contains("invalid_input") && early.contains("incomplete"), || early.clone());
        let staged_early = c.control("turn.prompt", json!({"text": "덜 올림", "stagedImages": [{"id": id}]}), None, T).map_or_else(|e| brief(&e), |_| "받아짐".into());
        info("끝나지 않은 업로드로 프롬프트", &staged_early);
        r.check("끝나지 않은 업로드로 프롬프트하면 invalid_input", staged_early.contains("invalid_input") && staged_early.contains("not finished"), || staged_early.clone());
        let _ = c.discard_image(&id, T);
    }
    for (name, input) in [
        ("형식 bmp", json!({"mimeType": "image/bmp", "byteLength": 1, "sha256": "a".repeat(64)})),
        ("길이 0", json!({"mimeType": "image/png", "byteLength": 0, "sha256": "a".repeat(64)})),
        ("20 MiB 초과", json!({"mimeType": "image/png", "byteLength": 20 * 1024 * 1024 + 1, "sha256": "a".repeat(64)})),
        ("sha256 형식", json!({"mimeType": "image/png", "byteLength": 1, "sha256": "XYZ"})),
        ("빈 batchId", json!({"mimeType": "image/png", "byteLength": 1, "sha256": "a".repeat(64), "batchId": ""})),
        ("모르는 칸", json!({"mimeType": "image/png", "byteLength": 1, "sha256": "a".repeat(64), "extra": 1})),
    ] {
        let out = raw(&mut c, "turn.image.begin", input);
        info(&format!("begin 검사 {name}"), &out);
        r.check(&format!("begin 검사 {name}은 invalid_input"), out.contains("invalid_input"), || out.clone());
    }
    let unknown_id = raw(&mut c, "turn.image.append", json!({"id": "nope", "sequence": 0, "data": "AAAA"}));
    info("모르는 id append", &unknown_id);
    r.check("모르는 id의 append는 resource_gone", unknown_id.contains("resource_gone"), || unknown_id.clone());

    // 클라이언트 쪽 사전 검사: 네트워크에 내보내지 않는다.
    let empty = c.upload_image(&[], Some("image/png"), None, T);
    r.check("빈 이미지는 보내기 전에 Empty", matches!(empty, Err(ImageError::Empty)), || format!("{empty:?}"));
    let huge = vec![0x89u8; gjc_sdk::image::MAX_IMAGE_BYTES + 1];
    let too_large = c.upload_image(&huge, Some("image/png"), None, T);
    r.check("20 MiB 초과는 보내기 전에 TooLarge", matches!(too_large, Err(ImageError::TooLarge { .. })), || format!("{too_large:?}"));
    let bmp = c.upload_image(&small, Some("image/bmp"), None, T);
    r.check("모르는 형식은 보내기 전에 UnsupportedMime", matches!(bmp, Err(ImageError::UnsupportedMime(_))), || format!("{bmp:?}"));
    let mismatch = c.upload_image(&small, Some("image/jpeg"), None, T);
    r.check("형식 불일치는 보내기 전에 MimeMismatch", matches!(mismatch, Err(ImageError::MimeMismatch { .. })), || format!("{mismatch:?}"));
    let sniff_fail = c.upload_image(b"not an image", None, None, T);
    r.check("내용으로 형식을 못 알아내면 UnsupportedMime", matches!(sniff_fail, Err(ImageError::UnsupportedMime(_))), || format!("{sniff_fail:?}"));
    let bad_batch = c.upload_image(&small, None, Some(&"가".repeat(129)), T);
    r.check("129자 batchId는 보내기 전에 InvalidBatchId", matches!(bad_batch, Err(ImageError::InvalidBatchId)), || format!("{bad_batch:?}"));
    let many: Vec<&[u8]> = (0..=MAX_STAGED_IMAGES).map(|_| small.as_slice()).collect();
    let too_many = c.upload_images(&many, None, T);
    r.check("17장은 하나도 올리기 전에 TooMany", matches!(too_many, Err(ImageError::TooMany { count: 17 })), || format!("{too_many:?}"));
    let alive = c.upload_image(&small, None, None, T);
    r.check("사전 거절 뒤에도 업로드가 된다", alive.is_ok(), || format!("{:?}", alive.as_ref().err().map(brief_image)));
    if let Ok(img) = alive {
        let _ = c.discard_image(&img.id, T);
    }
    // 열두 장 올려 둔 채 다시 올려도 상한(동시 16)을 넘지 않으면 된다. 17번째 동시 업로드는 호스트가 busy로 거절한다.
    let mut open = Vec::new();
    for _ in 0..MAX_STAGED_IMAGES {
        if let Ok(id) = c.control("turn.image.begin", json!({"mimeType": "image/png", "byteLength": 1, "sha256": "a".repeat(64)}), None, T).map(|v| v["id"].as_str().unwrap_or_default().to_string()) {
            open.push(id);
        }
    }
    let busy = raw(&mut c, "turn.image.begin", json!({"mimeType": "image/png", "byteLength": 1, "sha256": "a".repeat(64)}));
    info("동시 업로드 17번째", &busy);
    r.check("동시 업로드 17번째는 busy", open.len() == MAX_STAGED_IMAGES && busy.contains("busy"), || format!("{} {busy}", open.len()));
    for id in &open {
        let _ = c.discard_image(id, T);
    }
    c.close();
    println!("SUMMARY pass={} fail={}", r.pass, r.fail);
    if r.fail > 0 {
        std::process::exit(1);
    }
}

fn base64_std(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

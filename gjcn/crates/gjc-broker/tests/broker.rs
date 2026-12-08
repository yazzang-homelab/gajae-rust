//! 브로커 프로세스 기반 시험: 소유 경합, 낡은 잠금 회수, 프레임 상한, 종료 뒤 잔여물, 버려짐, 소유 상실.
//! 프로세스 시험은 `examples/broker_proc`(`cargo test`가 함께 빌드한다)를 띄운다. 모든 경로는 임시 디렉터리 안이다.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use gjc_broker::discovery::{HEARTBEAT_TTL_MS, discovery_path, exit_record_path, read_discovery};
use gjc_broker::owner::{TOMBSTONE_PREFIX, lock_path};
use gjc_broker::{Broker, BrokerSettings, PACKAGE_GENERATION, StartOutcome};
use gjc_sdk_state::host_identity::broker_lock_host_identity;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn settings(dir: &Path) -> BrokerSettings {
    let mut s = BrokerSettings::new(dir);
    // 시험 프로세스가 감시 스레드의 SIGKILL을 맞지 않게 한다.
    s.liveness_hard_exit = false;
    s
}

async fn start_in_process(dir: &Path, tune: impl FnOnce(&mut BrokerSettings)) -> Arc<Broker> {
    let mut s = settings(dir);
    tune(&mut s);
    let broker = Broker::new(s);
    match broker.start().await {
        Ok(StartOutcome::Owned) => broker,
        Ok(StartOutcome::Yielded(_)) => panic!("다른 브로커에 양보했다"),
        Err(e) => panic!("시작 실패: {e}"),
    }
}

async fn connect(broker: &Broker) -> Ws {
    let d = broker.discovery().expect("게시된 discovery");
    connect_to(d.port, &d.token).await
}

async fn connect_to(port: u16, token: &str) -> Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/?token={token}")).await.expect("접속");
    let hello = next_json(&mut ws).await;
    assert_eq!(hello, json!({"type": "broker_hello", "protocolVersion": 3}));
    ws
}

async fn next_json(ws: &mut Ws) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("응답 시간 초과") {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
            Some(Ok(_)) => {}
            other => panic!("연결이 끊겼다: {other:?}"),
        }
    }
}

async fn request(ws: &mut Ws, id: &str, operation: &str) -> Value {
    ws.send(Message::text(json!({"type": "broker_request", "id": id, "operation": operation, "input": {}}).to_string())).await.unwrap();
    next_json(ws).await
}

fn example_binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let candidate = exe
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("examples").join("broker_proc"))
        .find(|path| path.exists())
        .unwrap_or_else(|| exe.parent().unwrap().parent().unwrap().join("examples").join("broker_proc"));
    assert!(candidate.exists(), "{}가 없다: cargo test가 examples를 빌드해야 한다", candidate.display());
    candidate
}

fn spawn_proc(dir: &Path, mode: Option<&str>, log: &str) -> Child {
    let stderr = fs::File::create(dir.join(log)).unwrap();
    let mut command = Command::new(example_binary());
    command.arg(dir);
    if let Some(mode) = mode {
        command.arg(mode);
    }
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(stderr).spawn().unwrap()
}

fn wait_for<T>(what: &str, limit: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(v) = probe() {
            return v;
        }
        assert!(Instant::now() < deadline, "시간 초과: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn exited(child: &mut Child) -> Option<i32> {
    child.try_wait().unwrap().map(|s| s.code().unwrap_or(-1))
}

fn live_discovery(dir: &Path) -> Option<gjc_broker::discovery::BrokerDiscovery> {
    read_discovery(dir, HEARTBEAT_TTL_MS).ok().flatten()
}

async fn shutdown_via_ws(port: u16, token: &str) {
    let mut ws = connect_to(port, token).await;
    // discovery 파일이 보이는 순간과 게시가 건강해지는 순간 사이(원본과 같은 틈)에는 unavailable이 올 수 있어 다시 시도한다.
    for attempt in 0..100 {
        let reply = request(&mut ws, "s", "broker.shutdown").await;
        if reply["ok"] == json!(true) {
            assert_eq!(reply, json!({"type": "broker_response", "id": "s", "ok": true, "result": {"accepted": true}}));
            return;
        }
        assert_eq!(reply["error"]["code"], json!("unavailable"), "{reply}");
        assert!(attempt < 99, "게시가 끝내 건강해지지 않았다");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn two_processes_start_together_one_owns_and_the_loser_exits_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut a = spawn_proc(dir, None, "a.log");
    let mut b = spawn_proc(dir, None, "b.log");
    // 진 쪽이 먼저 끝나고(종료 코드 0), 이긴 쪽은 계속 산다.
    let (loser_code, survivor) = wait_for("한쪽이 물러남", Duration::from_secs(30), || match (exited(&mut a), exited(&mut b)) {
        (Some(code), None) => Some((code, "b")),
        (None, Some(code)) => Some((code, "a")),
        (Some(x), Some(y)) => panic!("둘 다 끝났다: {x} {y}"),
        (None, None) => None,
    });
    assert_eq!(loser_code, 0, "경합에서 진 분리 기동은 정상 종료한다");
    let winner = if survivor == "a" { &mut a } else { &mut b };
    let live = wait_for("승자 discovery", Duration::from_secs(10), || live_discovery(dir));
    assert_eq!(live.pid, winner.id(), "discovery는 이긴 프로세스의 것이다");
    assert_eq!(live.package_generation, PACKAGE_GENERATION);
    assert!(exited(winner).is_none());
    // 정리: shutdown RPC로 내려 보낸다.
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(shutdown_via_ws(live.port, &live.token));
    let code = wait_for("승자 종료", Duration::from_secs(15), || exited(winner));
    assert_eq!(code, 0, "shutdown 요청은 정상 종료");
    assert!(!discovery_path(dir).exists(), "shutdown 뒤 discovery가 없다");
    assert!(!lock_path(dir).exists(), "shutdown 뒤 lock이 없다");
    let exit: Value = serde_json::from_str(&fs::read_to_string(exit_record_path(dir)).unwrap()).unwrap();
    assert_eq!((exit["mode"].as_str(), exit["reason"].as_str()), (Some("owned-root"), Some("shutdown-request")));
    assert_eq!(exit["pid"].as_u64(), Some(u64::from(live.pid)));
}

#[test]
fn kill_dash_nine_leaves_a_stale_lock_and_the_next_start_reclaims_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut first = spawn_proc(dir, None, "first.log");
    let dead = wait_for("첫 브로커 발행", Duration::from_secs(15), || live_discovery(dir));
    // SAFETY: 우리가 띄운 자식 프로세스에 SIGKILL을 보낸다.
    unsafe { libc::kill(first.id() as i32, libc::SIGKILL) };
    let _ = first.wait();
    assert!(lock_path(dir).join("owner.json").exists(), "kill -9는 잠금을 남긴다");
    assert!(read_discovery(dir, HEARTBEAT_TTL_MS).unwrap().is_none(), "죽은 소유자의 discovery는 유효하지 않다");
    let mut second = spawn_proc(dir, None, "second.log");
    let live = wait_for("두 번째 브로커 발행", Duration::from_secs(15), || live_discovery(dir).filter(|d| d.pid != dead.pid));
    assert_eq!(live.pid, second.id());
    let tombstones = fs::read_dir(dir.join("sdk")).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with(TOMBSTONE_PREFIX)).count();
    assert_eq!(tombstones, 1, "회수한 낡은 잠금은 옆으로 치워 둔다");
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(shutdown_via_ws(live.port, &live.token));
    assert_eq!(wait_for("종료", Duration::from_secs(15), || exited(&mut second)), 0);
    assert!(!lock_path(dir).exists());
}

#[test]
fn broker_run_loses_to_a_live_owner_with_exit_one_and_signals_map_to_143_and_130() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut owner = spawn_proc(dir, Some("run"), "owner.log");
    let _live = wait_for("소유자 발행", Duration::from_secs(15), || live_discovery(dir));
    let mut rival = spawn_proc(dir, Some("run"), "rival.log");
    assert_eq!(wait_for("경쟁자 종료", Duration::from_secs(15), || exited(&mut rival)), 1, "`broker run`은 남의 브로커를 은퇴시키지 않고 1로 끝난다");
    let log = fs::read_to_string(dir.join("rival.log")).unwrap();
    assert!(log.contains("another SDK broker already owns"), "{log}");
    assert_eq!(live_discovery(dir).map(|d| d.pid), Some(owner.id()), "소유자는 그대로");
    // SAFETY: 우리가 띄운 자식 프로세스에 신호를 보낸다.
    unsafe { libc::kill(owner.id() as i32, libc::SIGTERM) };
    assert_eq!(wait_for("SIGTERM 종료", Duration::from_secs(15), || exited(&mut owner)), 143);
    assert!(!discovery_path(dir).exists() && !lock_path(dir).exists());
    let exit: Value = serde_json::from_str(&fs::read_to_string(exit_record_path(dir)).unwrap()).unwrap();
    assert_eq!((exit["reason"].as_str(), exit["signal"].as_str(), exit["mode"].as_str()), (Some("signal"), Some("SIGTERM"), Some("owned-root")));

    let mut again = spawn_proc(dir, Some("run"), "again.log");
    wait_for("재발행", Duration::from_secs(15), || live_discovery(dir));
    // SAFETY: 위와 같다.
    unsafe { libc::kill(again.id() as i32, libc::SIGINT) };
    assert_eq!(wait_for("SIGINT 종료", Duration::from_secs(15), || exited(&mut again)), 130);
    let exit: Value = serde_json::from_str(&fs::read_to_string(exit_record_path(dir)).unwrap()).unwrap();
    assert_eq!(exit["signal"].as_str(), Some("SIGINT"));
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_over_four_mib_are_rejected_but_the_connection_stays_usable() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |_| {}).await;
    let mut ws = connect(&broker).await;
    // 정확히 4 MiB인 유효한 프레임은 받는다.
    let frame = |size: usize| {
        let head = r#"{"type":"broker_request","id":"big","operation":"broker.status","input":{},"pad":""#;
        let tail = r#""}"#;
        format!("{head}{}{tail}", "x".repeat(size - head.len() - tail.len()))
    };
    let exact = frame(4 * 1024 * 1024);
    assert_eq!(exact.len(), 4 * 1024 * 1024);
    ws.send(Message::text(exact)).await.unwrap();
    let reply = next_json(&mut ws).await;
    assert_eq!((reply["id"].as_str(), reply["ok"].as_bool()), (Some("big"), Some(true)));
    // 4 MiB + 1은 payload_too_large(id 없이), 그 뒤에도 같은 연결로 요청이 된다.
    ws.send(Message::text(frame(4 * 1024 * 1024 + 1))).await.unwrap();
    let rejected = next_json(&mut ws).await;
    assert_eq!(rejected, json!({"type": "broker_response", "ok": false, "error": {"code": "payload_too_large", "message": "broker JSON frame exceeds 4 MiB limit"}}));
    let after = request(&mut ws, "after", "broker.status").await;
    assert_eq!((after["id"].as_str(), after["ok"].as_bool()), (Some("after"), Some(true)), "거절 뒤에도 연결이 산다");
    // 8 MiB를 넘으면 WebSocket 계층이 연결을 끊는다(원본 Bun maxPayloadLength).
    let _ = ws.send(Message::text("x".repeat(8 * 1024 * 1024 + 1))).await;
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_))) => {}
                _ => return,
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "8 MiB 초과 프레임은 연결을 끊는다");
    broker.stop(gjc_broker::StopRequest::ShutdownRequest).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_gates_and_frame_validation_use_the_original_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |_| {}).await;
    let d = broker.discovery().unwrap();
    let raw = |request: String| async move {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", d.port)).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_string(&mut out)).await;
        out
    };
    let plain = raw("GET / HTTP/1.1\r\nhost: x\r\n\r\n".to_string()).await;
    assert!(plain.starts_with("HTTP/1.1 426 Upgrade Required") && plain.ends_with("Upgrade Required"), "{plain}");
    let ws_headers = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let bad = raw(format!("GET /?token=nope HTTP/1.1\r\nhost: x\r\n{ws_headers}\r\n")).await;
    assert!(bad.starts_with("HTTP/1.1 401 Unauthorized") && bad.ends_with("Unauthorized"), "{bad}");
    let missing = raw(format!("GET / HTTP/1.1\r\nhost: x\r\n{ws_headers}\r\n")).await;
    assert!(missing.starts_with("HTTP/1.1 401 Unauthorized"), "{missing}");

    let mut ws = connect(&broker).await;
    let send = |text: &str| ws_send(text.to_string());
    async fn ws_send(_: String) {}
    let _ = send;
    for (frame, expected) in [
        ("not json", json!({"type": "broker_response", "ok": false, "error": {"code": "invalid_input", "message": "malformed JSON"}})),
        ("5", json!({"type": "broker_response", "ok": false, "error": {"code": "invalid_input", "message": "invalid broker frame"}})),
        (r#"{"type":"x"}"#, json!({"type": "broker_response", "ok": false, "error": {"code": "invalid_input", "message": "invalid broker frame"}})),
        (r#"{"type":"broker_request"}"#, json!({"type": "broker_response", "ok": false, "error": {"code": "invalid_input", "message": "request id is required"}})),
        (r#"{"type":"broker_request","id":""}"#, json!({"type": "broker_response", "id": "", "ok": false, "error": {"code": "invalid_input", "message": "request id is required"}})),
        (r#"{"type":"broker_request","id":"a","operation":"nope","input":{}}"#, json!({"type": "broker_response", "id": "a", "ok": false, "error": {"code": "unknown_operation", "message": "unknown broker operation"}})),
        (r#"{"type":"broker_request","id":"a","operation":"broker.status"}"#, json!({"type": "broker_response", "id": "a", "ok": false, "error": {"code": "invalid_input", "message": "request input must be an object"}})),
        (r#"{"type":"broker_request","id":"a","operation":"broker.status","input":[]}"#, json!({"type": "broker_response", "id": "a", "ok": false, "error": {"code": "invalid_input", "message": "request input must be an object"}})),
        (r#"{"type":"broker_request","id":"a","operation":"broker.status","input":{},"idempotencyKey":5}"#, json!({"type": "broker_response", "id": "a", "ok": false, "error": {"code": "invalid_input", "message": "idempotencyKey must be a string"}})),
        // 이름은 원본이 알지만 이 브로커가 다루지 않는 연산(`task.dag`)은 모르는 연산과 같은 코드로 거절한다.
        (r#"{"type":"broker_request","id":"a","operation":"task.dag","input":{}}"#, json!({"type": "broker_response", "id": "a", "ok": false, "error": {"code": "unknown_operation", "message": "unknown broker operation"}})),
        // session.spawn은 키 없는 요청을 입력 검사에서 거절한다(원본 실측).
        (r#"{"type":"broker_request","id":"a","operation":"session.spawn","input":{}}"#, json!({"type": "broker_response", "id": "a", "ok": false, "error": {"code": "invalid_input", "message": "idempotencyKey is required for session.spawn"}})),
    ] {
        ws.send(Message::text(frame)).await.unwrap();
        assert_eq!(next_json(&mut ws).await, expected, "프레임 {frame}");
    }
    let status = request(&mut ws, "st", "broker.status").await;
    let result = status["result"].as_object().unwrap();
    let keys: Vec<&str> = result.keys().map(String::as_str).collect();
    assert_eq!(keys[..5], ["version", "protocolVersion", "packageGeneration", "runtime", "ownerId"]);
    assert_eq!(keys.last(), Some(&"capabilities"));
    assert_eq!((result["token"].as_str(), result["packageGeneration"].as_str()), (Some("[redacted]"), Some(PACKAGE_GENERATION)));
    assert_eq!(result["capabilities"], json!({"ephemeralSessions": true}));
    let diagnostics = request(&mut ws, "dg", "broker.diagnostics").await;
    let report = &diagnostics["result"];
    assert_eq!(report["diagnosticProtocol"], json!(1));
    assert_eq!(report["identity"]["pid"], json!(std::process::id()));
    assert_eq!(report["generation"].as_str().map(str::len), Some(32));
    assert!(report.to_string().contains(d.owner_id.as_str()) && !report.to_string().contains(&d.token), "진단에 토큰은 없다");
    broker.stop(gjc_broker::StopRequest::ShutdownRequest).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_on_one_socket_are_served_in_parallel_and_shutdown_replies_before_stopping() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |_| {}).await;
    let mut ws = connect(&broker).await;
    for i in 0..20 {
        ws.send(Message::text(json!({"type": "broker_request", "id": format!("r{i}"), "operation": "broker.status", "input": {}}).to_string())).await.unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    for _ in 0..20 {
        let reply = next_json(&mut ws).await;
        assert_eq!(reply["ok"], json!(true));
        seen.insert(reply["id"].as_str().unwrap().to_string());
    }
    assert_eq!(seen.len(), 20, "응답은 요청 id로 짝지어진다(순서는 보장되지 않는다)");
    let reply = request(&mut ws, "bye", "broker.shutdown").await;
    assert_eq!(reply, json!({"type": "broker_response", "id": "bye", "ok": true, "result": {"accepted": true}}));
    // 정지 예약 사이의 요청은 unavailable(id 없음). 이미 끊겼다면 연결 종료로 본다.
    ws.send(Message::text(json!({"type": "broker_request", "id": "late", "operation": "broker.status", "input": {}}).to_string())).await.ok();
    broker.completion().await;
    let dir = tmp.path();
    assert!(!discovery_path(dir).exists(), "shutdown 뒤 discovery가 없다");
    assert!(!lock_path(dir).exists(), "shutdown 뒤 lock이 없다");
    assert_eq!(broker.terminal().map(|t| (t.mode.as_str(), t.reason.as_str())), Some(("owned-root", "shutdown-request")));
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", broker.settings.port.max(1))).await.is_err() || broker.client_count() == 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_advances_in_place_and_keeps_the_record_fresh() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |s| s.heartbeat_ttl_ms = 150).await;
    let first: Value = serde_json::from_str(&fs::read_to_string(discovery_path(tmp.path())).unwrap()).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let second: Value = serde_json::from_str(&fs::read_to_string(discovery_path(tmp.path())).unwrap()).unwrap();
    assert!(second["heartbeatAt"].as_u64() > first["heartbeatAt"].as_u64(), "하트비트가 앞으로 간다");
    assert_eq!(second["token"], first["token"]);
    assert!(read_discovery(tmp.path(), 150).unwrap().is_some(), "TTL 안에서 유효하다");
    assert_eq!(second["heartbeatAt"].to_string().len(), 13, "고정 폭 13자리");
    broker.stop(gjc_broker::StopRequest::ShutdownRequest).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_detached_broker_retires_itself_but_a_connected_client_keeps_it_alive() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |s| {
        s.heartbeat_ttl_ms = 150;
        s.reap_when_abandoned = true;
        s.abandoned_grace_ms = 300;
    })
    .await;
    let mut ws = connect(&broker).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(broker.terminal().is_none(), "붙은 클라이언트가 있으면 버려진 것이 아니다");
    assert_eq!(request(&mut ws, "x", "broker.status").await["ok"], json!(true));
    drop(ws);
    tokio::time::timeout(Duration::from_secs(10), broker.completion()).await.expect("버려지면 스스로 내려간다");
    assert_eq!(broker.terminal().map(|t| (t.mode.as_str(), t.reason.as_str())), Some(("owned-root", "abandoned")));
    assert!(!discovery_path(tmp.path()).exists() && !lock_path(tmp.path()).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_supervised_broker_never_retires_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |s| {
        s.heartbeat_ttl_ms = 150;
        s.reap_when_abandoned = false;
        s.abandoned_grace_ms = 100;
    })
    .await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(broker.terminal().is_none());
    broker.stop(gjc_broker::StopRequest::ShutdownRequest).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_published_root_stops_requests_and_shutdown_exits_as_lost_root() {
    let tmp = tempfile::tempdir().unwrap();
    let broker = start_in_process(tmp.path(), |s| s.heartbeat_ttl_ms = 150).await;
    let mut ws = connect(&broker).await;
    assert_eq!(request(&mut ws, "ok", "broker.status").await["ok"], json!(true));
    fs::remove_file(discovery_path(tmp.path())).unwrap();
    wait_async(|| !broker.owns_discovery()).await;
    let reply = request(&mut ws, "gone", "broker.status").await;
    assert_eq!(reply["error"]["code"], json!("unavailable"));
    assert_eq!(reply["error"]["message"], json!("broker publication is unavailable"));
    // 초기 게시를 마친 소유자는 discovery를 잃어도 인증된 shutdown으로 자기를 멈출 수 있다. 소유를 증명할 수 없으므로 lost-root이고 잠금은 남긴다.
    let bye = request(&mut ws, "bye", "broker.shutdown").await;
    assert_eq!(bye["ok"], json!(true));
    tokio::time::timeout(Duration::from_secs(10), broker.completion()).await.unwrap();
    assert_eq!(broker.terminal().map(|t| (t.mode.as_str(), t.reason.as_str())), Some(("lost-root", "shutdown-request")));
    assert!(lock_path(tmp.path()).exists(), "소유를 잃은 종료는 잠금을 남긴다(죽은 소유자 회수가 이어받는다)");
    let exit: Value = serde_json::from_str(&fs::read_to_string(exit_record_path(tmp.path())).unwrap()).unwrap();
    assert_eq!((exit["mode"].as_str(), exit["fenceReason"].as_str()), (Some("lost-root"), Some("suspect-unpublished")));
}

async fn wait_async(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "시간 초과");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn write_lock(dir: &Path, owner_host_id: Option<&str>, pid: u64) {
    let lock = lock_path(dir);
    fs::create_dir_all(&lock).unwrap();
    let mut record = json!({"version": 1, "ownerId": "ghost", "pid": pid, "acquiredAt": 1, "incarnation": "linux:1"});
    if let Some(host) = owner_host_id {
        record["ownerHostId"] = json!(host);
    }
    fs::write(lock.join("owner.json"), record.to_string()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn locks_of_other_hosts_or_without_host_id_are_refused_and_left_alone() {
    for (host, expected) in [(Some("another-host"), "different host"), (None, "host-unqualified")] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // 죽은 pid여도 이 호스트의 기록이 아니면 회수하지 않는다.
        write_lock(dir, host, u64::from(i32::MAX as u32 - 1));
        let broker = Broker::new(settings(dir));
        let error = match broker.start().await {
            Err(e) => e,
            Ok(_) => panic!("다른 호스트의 잠금을 빼앗았다"),
        };
        assert!(error.contains(expected), "{error}");
        assert!(lock_path(dir).join("owner.json").exists(), "거절한 잠금은 그대로 둔다");
        assert!(!discovery_path(dir).exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_owner_of_this_host_is_reclaimed_and_a_reused_pid_counts_as_dead() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("sdk")).unwrap();
    let host = broker_lock_host_identity(dir).unwrap().owner_host_id;
    write_lock(dir, Some(&host), u64::from(i32::MAX as u32 - 1));
    let broker = start_in_process(dir, |_| {}).await;
    assert!(broker.owns_discovery());
    let tombstones = fs::read_dir(dir.join("sdk")).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with(TOMBSTONE_PREFIX)).count();
    assert_eq!(tombstones, 1);
    broker.stop(gjc_broker::StopRequest::ShutdownRequest).await;
    assert!(!lock_path(dir).exists());

    // 살아 있는 pid지만 기록된 시작 틱이 다르면 pid 재사용이므로 회수한다(여기서는 init=pid 1을 쓴다).
    write_lock(dir, Some(&host), 1);
    let broker = start_in_process(dir, |_| {}).await;
    assert!(broker.owns_discovery());
    broker.stop(gjc_broker::StopRequest::ShutdownRequest).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_broker_in_the_same_directory_yields_to_the_first() {
    let tmp = tempfile::tempdir().unwrap();
    let first = start_in_process(tmp.path(), |_| {}).await;
    let second = Broker::new(settings(tmp.path()));
    match second.start().await {
        Ok(StartOutcome::Yielded(live)) => assert_eq!(live.owner_id, first.owner_id()),
        Ok(StartOutcome::Owned) => panic!("두 브로커가 모두 소유했다"),
        Err(e) => panic!("{e}"),
    }
    assert!(!second.owns_discovery());
    assert_eq!(live_discovery(tmp.path()).map(|d| d.owner_id), Some(first.owner_id().to_string()));
    first.stop(gjc_broker::StopRequest::ShutdownRequest).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn committed_restart_intent_and_unsupported_state_versions_block_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("sdk")).unwrap();
    let far = gjc_sdk_state::now_ms() as u64 + 60_000;
    fs::write(dir.join("sdk/broker.restart.json"), json!({"requestId": "r", "lease": "l", "expiresAt": far, "phase": "committed"}).to_string()).unwrap();
    let error = Broker::new(settings(dir)).start().await.err().expect("시작이 막힌다");
    assert!(error.contains("committed SDK broker restart is active"), "{error}");
    assert!(!lock_path(dir).exists());
    fs::remove_file(dir.join("sdk/broker.restart.json")).unwrap();
    fs::write(dir.join("sdk/broker.json"), json!({"version": 2}).to_string()).unwrap();
    assert!(Broker::new(settings(dir)).start().await.is_err(), "지원하지 않는 상태 버전은 fail-closed");
}

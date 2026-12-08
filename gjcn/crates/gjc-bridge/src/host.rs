//! 세션 호스트에 보내는 요청.
//!
//! - [`Host`]: 요청마다 짧은 연결을 새로 맺는다(따라가기 연결과 섞이지 않게). 조회와, 누가 보냈는지가 상관없는 제어에 쓴다.
//! - [`Lane`]: 세션에 붙여 두는 연결 하나. 턴을 시작하고 멈추는 제어에 쓴다.
//!   원본 호스트는 `turn.abort`를 그 턴을 시작한 연결에게만 허용한다(원본 `sdk/host/session-runtime.ts:3401-3407,4905-4909`).
//!   다른 연결이 보내면 턴이 돌고 있어도 `{aborted:false, turn:"no_active_turn"}`로 답한다. 그래서 시작과 멈춤은 같은 연결로 보내야 한다.

use gjc_sdk::{Client, Endpoint, SdkError};
use serde_json::{Value, json};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

/// 보통 요청의 응답 제한 시간.
const QUICK: Duration = Duration::from_secs(30);
/// 끝나야 답하는 요청(`compaction.run`)의 제한 시간.
const SLOW: Duration = Duration::from_secs(600);

#[derive(Debug, PartialEq, Eq)]
pub enum HostError {
    /// 호스트가 거절했다. `code`는 원본 오류 코드다.
    Rejected { code: String, message: String },
    /// 호스트에 닿지 못했거나 답을 받지 못했다. 요청이 전달됐는지 알 수 없을 수 있다.
    Unreachable(String),
}

impl HostError {
    pub fn code(&self) -> Option<&str> {
        match self {
            HostError::Rejected { code, .. } => Some(code),
            HostError::Unreachable(_) => None,
        }
    }

    /// 호스트가 다른 라이브 세션이 점유 중(`live_session` / `session_held`)이라고 거절했는지.
    pub fn is_live_session(&self) -> bool {
        matches!(self.code(), Some("live_session" | "session_held"))
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostError::Rejected { code, message } => write!(f, "{code}: {message}"),
            HostError::Unreachable(m) => write!(f, "{m}"),
        }
    }
}

/// `cwd`에서 살아 있는 세션들의 endpoint.
pub fn live_endpoints(cwd: &Path) -> Vec<Endpoint> {
    gjc_sdk::discover(cwd).0.into_iter().filter(Endpoint::host_alive).collect()
}

/// 붙어 있는 세션 하나. 복제본들은 턴 제어용 연결([`Lane`]) 하나를 같이 쓴다.
#[derive(Debug, Clone)]
pub struct Host {
    pub cwd: PathBuf,
    pub session_id: String,
    lane: Arc<Lane>,
}

impl Host {
    pub fn new(cwd: &Path, session_id: &str) -> Host {
        Host { cwd: cwd.to_path_buf(), session_id: session_id.to_string(), lane: Arc::new(Lane::open(cwd.to_path_buf(), session_id.to_string())) }
    }

    pub fn endpoint(&self) -> Option<Endpoint> {
        endpoint_of(&self.cwd, &self.session_id)
    }

    /// 턴을 시작하거나 멈추는 제어 명령(`turn.prompt`, `turn.steer`, `turn.abort`, `skill.invoke`, `retry.now`)을
    /// 세션에 붙여 둔 연결로 보낸다. 호스트는 턴을 시작한 연결에게만 그 턴을 멈추게 해 준다.
    pub fn turn_control(&self, operation: &str, input: Value, key: Option<&str>) -> Result<Value, HostError> {
        self.lane.control(operation, input, key)
    }

    /// 제어 명령을 보내고 결과(`result`)를 돌려준다.
    pub fn control(&self, operation: &str, input: Value, key: Option<&str>) -> Result<Value, HostError> {
        self.command(operation, input, key, false, QUICK)
    }

    /// 되돌릴 수 없는 제어 명령을 `confirm: true`로 보낸다.
    pub fn control_confirmed(&self, operation: &str, input: Value) -> Result<Value, HostError> {
        self.command(operation, input, None, true, QUICK)
    }

    /// 끝나야 답이 오는 제어 명령(최대 10분).
    pub fn control_slow(&self, operation: &str, input: Value) -> Result<Value, HostError> {
        self.command(operation, input, None, false, SLOW)
    }

    /// 조회 결과의 항목들(`page.items`). 여러 쪽으로 나뉘어 오면 같은 연결에서 끝까지 이어 받는다.
    pub fn query(&self, query: &str) -> Result<Vec<Value>, HostError> {
        again_if_snapshot_lost(query, || self.query_once(query))
    }

    fn query_once(&self, query: &str) -> Result<Vec<Value>, HostError> {
        let mut client = self.connect()?;
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        // 쪽 수 상한: 호스트가 끝없이 다음 쪽을 주는 경우를 막는다.
        for _ in 0..200 {
            let sent = client.request_query_page(query, json!({}), cursor.as_deref()).map_err(unreachable);
            let page = match sent.and_then(|id| await_reply(&mut client, &id, "query_response", "page", QUICK)) {
                Ok(page) => page,
                Err(e) => {
                    client.close();
                    return Err(e);
                }
            };
            items.extend(page.get("items").and_then(Value::as_array).cloned().unwrap_or_default());
            cursor = page.get("continuationCursor").and_then(Value::as_str).map(str::to_string);
            if page.get("complete").and_then(Value::as_bool) != Some(false) || cursor.is_none() {
                break;
            }
        }
        client.close();
        Ok(items)
    }

    /// 목록이 아니라 값 하나를 돌려주는 조회(`turn.result` 등)의 결과(`result`). 입력을 같이 보낸다.
    pub fn lookup(&self, query: &str, input: Value) -> Result<Value, HostError> {
        again_if_snapshot_lost(query, || {
            let mut client = self.connect()?;
            let outcome = client.request_query(query, input.clone()).map_err(unreachable).and_then(|id| await_reply(&mut client, &id, "query_response", "result", QUICK));
            client.close();
            outcome
        })
    }

    fn connect(&self) -> Result<Client, HostError> {
        connect(&self.cwd, &self.session_id)
    }

    fn command(&self, operation: &str, input: Value, key: Option<&str>, confirm: bool, limit: Duration) -> Result<Value, HostError> {
        let mut client = self.connect()?;
        let sent = if confirm { client.request_confirmed_control(operation, input, key) } else { client.request_control(operation, input, key) };
        let outcome = sent.map_err(unreachable).and_then(|id| await_reply(&mut client, &id, "control_response", "result", limit));
        client.close();
        outcome
    }
}

/// 스냅샷 파일을 잃은 조회를 다시 보내는 횟수.
const SNAPSHOT_RETRIES: usize = 2;
/// 다시 보내기 전에 쉬는 시간. 호스트가 지우던 파일을 마저 지울 틈을 준다.
const SNAPSHOT_PAUSE: Duration = Duration::from_millis(50);

/// 호스트가 조회 결과를 스냅샷으로 쓰다가 자기 파일을 잃은 오류인지.
///
/// 원본 0.20.0의 결함이다(원본 `sdk/host/query/revision-store.ts:630,695,1188-1195`, 실측 2026-11-11 19:17:34 실사용 봇의 `skill.list`,
/// 재현과 수정은 `appclone/patches/0007-…`). 스냅샷 조각 파일은 내용의 해시가 이름인데, 새 조회가 조각을 쓴 뒤 참조를 잡기 전에
/// 동시에 온 다른 조회가 만료된(15분) 옛 결과를 치우면 같은 이름의 파일이 지워진다. 그러면 호스트는
/// `ENOENT: … open '…/sdk/snapshots/<세션>/objects/<해시>'`로 답한다. 오래 쉬었다가 조회를 동시에 보낼 때 난다(브리지가 다시 붙을 때).
/// 옛 결과는 그때 이미 치워졌으므로 다시 보내면 된다. 조회는 세션을 바꾸지 않는다.
fn snapshot_lost(e: &HostError) -> bool {
    matches!(
        e,
        HostError::Rejected { code, message }
            if code == "ENOENT"
                && message.contains("/objects/")
                && (message.contains("/sdk/snapshots/") || message.contains("/sdk_snapshots/") || message.contains("gjc-sdk-snapshots-"))
    )
}

/// 조회를 보내고, 스냅샷 파일을 잃은 오류([`snapshot_lost`])면 잠깐 쉬었다가 다시 보낸다. 다른 오류와 마지막 시도의 오류는 그대로 돌려준다.
fn again_if_snapshot_lost<T>(query: &str, mut attempt: impl FnMut() -> Result<T, HostError>) -> Result<T, HostError> {
    let mut retried = 0;
    loop {
        match attempt() {
            Err(e) if retried < SNAPSHOT_RETRIES && snapshot_lost(&e) => {
                retried += 1;
                crate::log("조회", &format!("{query}: 호스트가 스냅샷 파일을 잃었습니다. 다시 보냅니다({retried}/{SNAPSHOT_RETRIES})"));
                std::thread::sleep(SNAPSHOT_PAUSE);
            }
            outcome => return outcome,
        }
    }
}

fn endpoint_of(cwd: &Path, session_id: &str) -> Option<Endpoint> {
    live_endpoints(cwd).into_iter().find(|e| e.session_id == session_id)
}

fn connect(cwd: &Path, session_id: &str) -> Result<Client, HostError> {
    let endpoint = endpoint_of(cwd, session_id).ok_or_else(|| HostError::Unreachable("세션 호스트가 살아 있지 않습니다".into()))?;
    Client::connect(&endpoint, &[], Duration::from_secs(5)).map_err(unreachable)
}

fn unreachable(e: SdkError) -> HostError {
    HostError::Unreachable(e.to_string())
}

fn no_answer(limit: Duration) -> HostError {
    HostError::Unreachable(format!("세션이 {}초 안에 답하지 않았습니다. 전달됐는지 알 수 없습니다", limit.as_secs()))
}

/// 응답 프레임이 요청 `id`의 것이면 그 결과를 돌려준다. 성공이면 본문(`body` 필드), 실패면 호스트의 오류 코드와 문구.
fn reply_of(frame: &Value, id: &str, reply_type: &str, body: &str) -> Option<Result<Value, HostError>> {
    if frame.get("type").and_then(Value::as_str) != Some(reply_type) || frame.get("id").and_then(Value::as_str) != Some(id) {
        return None;
    }
    if frame.get("ok").and_then(Value::as_bool) == Some(true) {
        return Some(Ok(frame.get(body).cloned().unwrap_or(Value::Null)));
    }
    let field = |p: &str| frame.pointer(p).and_then(Value::as_str).unwrap_or_default().to_string();
    Some(Err(HostError::Rejected { code: field("/error/code"), message: field("/error/message") }))
}

/// 요청 `id`의 응답을 기다려 그 본문(`body` 필드)을 돌려준다. 그 사이에 오는 다른 프레임(이벤트)은 넘긴다.
fn await_reply(client: &mut Client, id: &str, reply_type: &str, body: &str, limit: Duration) -> Result<Value, HostError> {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(no_answer(limit));
        }
        match client.next_frame(left) {
            Ok(frame) => {
                if let Some(outcome) = reply_of(&frame, id, reply_type, body) {
                    return outcome;
                }
            }
            Err(SdkError::Timeout) => {}
            Err(e) => return Err(HostError::Unreachable(format!("{e}. 전달됐는지 알 수 없습니다"))),
        }
    }
}

/// 응답을 기다리는 동안 소켓을 다시 보는 간격.
const LANE_POLL: Duration = Duration::from_millis(20);
/// 기다리는 요청이 없을 때, 쌓인 이벤트를 읽어 버리는 간격.
const LANE_IDLE: Duration = Duration::from_secs(1);

struct Job {
    operation: String,
    input: Value,
    key: Option<String>,
    reply: Sender<Result<Value, HostError>>,
}

struct Waiting {
    id: String,
    deadline: Instant,
    reply: Sender<Result<Value, HostError>>,
}

/// 세션에 붙여 두는 연결. 여러 스레드가 동시에 제어를 보낼 수 있고, 앞 요청의 답을 기다리는 동안에도 다음 요청이 나간다
/// (턴이 끝나야 답이 오는 요청이 `turn.abort`를 막지 않는다). 연결이 끊기면 다음 요청 때 다시 맺는다.
/// 다시 맺은 연결은 호스트에게 다른 연결이라, 그 전에 시작한 턴은 멈출 수 없게 된다.
pub struct Lane {
    /// 여러 스레드가 같이 쓰도록 잠근다(`Sender`는 버전에 따라 `Sync`가 아니다).
    jobs: Mutex<Sender<Job>>,
}

impl fmt::Debug for Lane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Lane")
    }
}

impl Lane {
    /// 연결 스레드를 띄운다. 연결은 첫 요청 때 맺는다. `Lane`을 버리면 스레드가 끝난다.
    pub fn open(cwd: PathBuf, session_id: String) -> Lane {
        let (jobs, rx) = channel();
        std::thread::spawn(move || run_lane(&cwd, &session_id, &rx));
        Lane { jobs: Mutex::new(jobs) }
    }

    /// 제어 명령을 보내고 결과(`result`)를 돌려준다. 30초 안에 답이 없으면 포기한다(요청은 호스트에 남아 있을 수 있다).
    pub fn control(&self, operation: &str, input: Value, key: Option<&str>) -> Result<Value, HostError> {
        let (reply, answer) = channel();
        let job = Job { operation: operation.to_string(), input, key: key.map(str::to_string), reply };
        let sent = match self.jobs.lock() {
            Ok(jobs) => jobs.send(job).is_ok(),
            Err(_) => false,
        };
        if !sent {
            return Err(HostError::Unreachable("세션 연결 스레드가 끝났습니다".into()));
        }
        // 연결 스레드가 제한 시간에 맞춰 반드시 답한다. 여유를 조금 더 둔다.
        answer.recv_timeout(QUICK + Duration::from_secs(10)).unwrap_or_else(|_| Err(no_answer(QUICK)))
    }
}

fn run_lane(cwd: &Path, session_id: &str, jobs: &Receiver<Job>) {
    let mut client: Option<Client> = None;
    let mut waiting: Vec<Waiting> = Vec::new();
    let drop_connection = |client: &mut Option<Client>, waiting: &mut Vec<Waiting>, why: &str| {
        if let Some(c) = client.take() {
            c.close();
        }
        for w in waiting.drain(..) {
            let _ = w.reply.send(Err(HostError::Unreachable(format!("{why}. 전달됐는지 알 수 없습니다"))));
        }
    };
    loop {
        // 기다리는 요청이 없으면 새 요청이 올 때까지 쉰다. 있으면 소켓을 보는 사이사이에 확인한다.
        let job = if waiting.is_empty() {
            match jobs.recv_timeout(LANE_IDLE) {
                Ok(job) => Some(job),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match jobs.try_recv() {
                Ok(job) => Some(job),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break,
            }
        };
        if let Some(job) = job {
            if client.is_none() {
                match connect(cwd, session_id) {
                    Ok(c) => client = Some(c),
                    Err(e) => {
                        let _ = job.reply.send(Err(e));
                        continue;
                    }
                }
            }
            let sent = match client.as_mut() {
                Some(c) => c.request_control(&job.operation, job.input, job.key.as_deref()),
                None => continue,
            };
            match sent {
                Ok(id) => waiting.push(Waiting { id, deadline: Instant::now() + QUICK, reply: job.reply }),
                Err(e) => {
                    let _ = job.reply.send(Err(unreachable(e)));
                    drop_connection(&mut client, &mut waiting, "세션과의 연결이 끊겼습니다");
                }
            }
            // 밀린 요청이 있으면 먼저 다 보낸다.
            continue;
        }
        if let Some(c) = client.as_mut() {
            // 기다리는 요청이 없을 때는 쌓인 이벤트만 읽어 버린다(호스트의 보내기 버퍼가 차지 않게).
            let mut wait = if waiting.is_empty() { Duration::from_millis(1) } else { LANE_POLL };
            loop {
                match c.next_frame(wait) {
                    Ok(frame) => {
                        let answered = waiting.iter().enumerate().find_map(|(i, w)| reply_of(&frame, &w.id, "control_response", "result").map(|outcome| (i, outcome)));
                        if let Some((i, outcome)) = answered {
                            let _ = waiting.swap_remove(i).reply.send(outcome);
                        }
                        wait = Duration::from_millis(1);
                    }
                    Err(SdkError::Timeout) => break,
                    Err(e) => {
                        drop_connection(&mut client, &mut waiting, &e.to_string());
                        break;
                    }
                }
            }
        }
        let now = Instant::now();
        waiting.retain(|w| {
            let live = w.deadline > now;
            if !live {
                let _ = w.reply.send(Err(no_answer(QUICK)));
            }
            live
        });
    }
    if let Some(c) = client.take() {
        c.close();
    }
}

/// 시험용 가짜 세션 호스트. 이 크레이트의 다른 모듈 시험도 쓴다.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tungstenite::{Message, WebSocket};

    /// 가짜 호스트가 연결 하나를 다루는 방식. 받은 제어 요청과 소켓을 받아, 연결을 계속 둘지 돌려준다.
    pub(crate) type Serve = dyn Fn(&Value, &mut WebSocket<TcpStream>, &mut Vec<Value>) -> bool + Send + Sync;

    pub(crate) fn reply(ws: &mut WebSocket<TcpStream>, request: &Value, body: Value) {
        let mut frame = json!({"type": "control_response", "id": request["id"]});
        if let (Some(obj), Some(extra)) = (frame.as_object_mut(), body.as_object()) {
            obj.extend(extra.clone());
        }
        ws.send(Message::text(frame.to_string())).unwrap();
    }

    /// 임시 작업 폴더에 endpoint 파일을 쓰고 가짜 호스트를 띄운다. 돌려주는 수는 지금까지 받은 연결 수다.
    pub(crate) fn fake_host(name: &str, serve: Arc<Serve>) -> (Host, Arc<AtomicUsize>) {
        let cwd = std::env::temp_dir().join(format!("gjc-bridge-lane-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        let dir = gjc_sdk::endpoint_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = json!({"version": 1, "sessionId": "s1", "url": format!("ws://127.0.0.1:{port}/"), "token": "t", "pid": std::process::id()});
        std::fs::write(dir.join("s1.json"), body.to_string()).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let serve = serve.clone();
                std::thread::spawn(move || {
                    let mut ws = tungstenite::accept(stream).unwrap();
                    ws.send(Message::text(json!({"type":"hello","protocolVersion":3,"connectionId":"c","capabilities":[]}).to_string())).unwrap();
                    let mut held = Vec::new();
                    while let Ok(Message::Text(t)) = ws.read() {
                        let frame: Value = serde_json::from_str(t.as_str()).unwrap();
                        if frame["type"] == "control_request" && !serve(&frame, &mut ws, &mut held) {
                            return;
                        }
                    }
                });
            }
        });
        (Host::new(&cwd, "s1"), accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Serve, fake_host, reply};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn 앞_요청이_답을_기다리는_동안에도_같은_연결로_멈춤이_나간다() {
        // 원본 호스트처럼: 턴이 끝나야 답하는 요청은 붙들어 두고, 멈춤이 오면 멈춤에 먼저 답한 뒤 붙든 요청에 답한다.
        let serve: Arc<Serve> = Arc::new(|request, ws, held| {
            if request["operation"] == "turn.abort" {
                reply(ws, request, json!({"ok": true, "result": {"aborted": true}}));
                for waiting in held.drain(..) {
                    reply(ws, &waiting, json!({"ok": true, "result": {"accepted": true}}));
                }
            } else {
                held.push(request.clone());
            }
            true
        });
        let (host, accepted) = fake_host("abort", serve);
        let slow = {
            let host = host.clone();
            std::thread::spawn(move || (host.turn_control("turn.prompt", json!({"text": "일"}), Some("k1")), Instant::now()))
        };
        std::thread::sleep(Duration::from_millis(150));
        let abort = host.turn_control("turn.abort", json!({}), None);
        let aborted_at = Instant::now();
        assert_eq!(abort, Ok(json!({"aborted": true})));
        let (prompt, prompt_at) = slow.join().unwrap();
        assert_eq!(prompt, Ok(json!({"accepted": true})));
        assert!(prompt_at >= aborted_at - Duration::from_millis(50), "붙든 요청은 멈춤 뒤에 답을 받는다");
        assert_eq!(accepted.load(Ordering::SeqCst), 1, "호스트는 턴을 시작한 연결에게만 멈춤을 허용하므로 두 요청이 같은 연결이어야 한다");
    }

    #[test]
    fn 호스트의_거절은_코드와_문구로_돌려준다() {
        let serve: Arc<Serve> = Arc::new(|request, ws, _| {
            reply(ws, request, json!({"ok": false, "error": {"code": "turn_not_active", "message": "No active turn."}}));
            true
        });
        let (host, _) = fake_host("reject", serve);
        let refused = host.turn_control("turn.steer", json!({"text": "x"}), None);
        assert_eq!(refused, Err(HostError::Rejected { code: "turn_not_active".into(), message: "No active turn.".into() }));
    }

    #[test]
    fn 연결이_끊기면_기다리던_요청은_실패하고_다음_요청은_다시_맺는다() {
        // 첫 요청에는 답하지 않고 연결을 끊는다. 그 뒤의 연결에서는 바로 답한다.
        let seen = Arc::new(AtomicUsize::new(0));
        let serve: Arc<Serve> = {
            let seen = seen.clone();
            Arc::new(move |request, ws, _| {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    return false;
                }
                reply(ws, request, json!({"ok": true, "result": {"accepted": true}}));
                true
            })
        };
        let (host, accepted) = fake_host("reconnect", serve);
        let lost = host.turn_control("turn.prompt", json!({"text": "첫"}), None);
        assert!(matches!(&lost, Err(HostError::Unreachable(m)) if m.contains("전달됐는지 알 수 없습니다")), "{lost:?}");
        assert_eq!(host.turn_control("turn.prompt", json!({"text": "둘"}), None), Ok(json!({"accepted": true})));
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    /// 실사용 봇이 받은 오류의 모양(2026-11-11 19:17:34, 경로의 해시만 줄였다).
    fn lost() -> HostError {
        let message = "ENOENT: no such file or directory, open '/root/gjc-discord/.gjc/state/sdk/snapshots/01a1c84a-8a7d-7647-a101-2582113ecd66/objects/67bb9744e26ef752'";
        HostError::Rejected { code: "ENOENT".into(), message: message.into() }
    }

    #[test]
    fn 스냅샷_파일을_잃은_조회는_다시_보낸다() {
        let mut calls = 0;
        let outcome = again_if_snapshot_lost("Q11", || {
            calls += 1;
            if calls <= 2 { Err(lost()) } else { Ok(calls) }
        });
        assert_eq!((outcome, calls), (Ok(3), 3));
    }

    #[test]
    fn 계속_잃으면_정해진_횟수_뒤에_그_오류를_돌려준다() {
        let mut calls = 0;
        let outcome: Result<(), HostError> = again_if_snapshot_lost("Q11", || {
            calls += 1;
            Err(lost())
        });
        assert_eq!((outcome, calls), (Err(lost()), 1 + SNAPSHOT_RETRIES));
    }

    #[test]
    fn 다른_오류는_다시_보내지_않는다() {
        let others = [
            HostError::Rejected { code: "ENOENT".into(), message: "ENOENT: no such file or directory, open '/root/work/objects/a.txt'".into() },
            HostError::Rejected { code: "resource_gone".into(), message: "/tmp/gjc-sdk-snapshots-ab12/objects/67bb".into() },
            HostError::Rejected { code: "ENOENT".into(), message: "ENOENT: no such file or directory, open '/root/x/.gjc/state/sdk/snapshots/s1/manifests/67bb.json'".into() },
            HostError::Unreachable("ENOENT /sdk/snapshots/s1/objects/67bb".into()),
        ];
        for error in others {
            let mut calls = 0;
            let outcome: Result<(), HostError> = again_if_snapshot_lost("Q11", || {
                calls += 1;
                Err(match &error {
                    HostError::Rejected { code, message } => HostError::Rejected { code: code.clone(), message: message.clone() },
                    HostError::Unreachable(m) => HostError::Unreachable(m.clone()),
                })
            });
            assert_eq!((outcome, calls), (Err(error), 1));
        }
        // 저장 폴더 없이 도는 호스트는 임시 폴더에 쓴다(원본 `revision-store.ts:1129`).
        assert!(snapshot_lost(&HostError::Rejected { code: "ENOENT".into(), message: "ENOENT: no such file or directory, open '/tmp/gjc-sdk-snapshots-ab12/objects/67bb'".into() }));
        assert!(snapshot_lost(&HostError::Rejected {
            code: "ENOENT".into(),
            message: "ENOENT: no such file or directory, open '/root/.gjc/state/sdk_snapshots/s1/objects/67bb'".into(),
        }));
        assert!(HostError::Rejected { code: "live_session".into(), message: "Session is open in another window.".into() }.is_live_session());
        assert!(HostError::Rejected { code: "session_held".into(), message: "Session is open in another window.".into() }.is_live_session());
        assert!(!HostError::Rejected { code: "turn_not_active".into(), message: "No active turn.".into() }.is_live_session());
        assert!(!HostError::Unreachable("live_session".into()).is_live_session());
    }

    #[test]
    fn 호스트가_없으면_바로_실패한다() {
        let cwd = std::env::temp_dir().join(format!("gjc-bridge-lane-none-{}", std::process::id()));
        let host = Host::new(&cwd, "없음");
        let started = Instant::now();
        assert_eq!(host.turn_control("turn.abort", json!({}), None), Err(HostError::Unreachable("세션 호스트가 살아 있지 않습니다".into())));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

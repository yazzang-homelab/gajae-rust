//! 세션 하나를 끊김 없이 따라가는 구독자. add-on(텔레그램·디스코드·앱 중계)의 공통 코어다.
//!
//! 원본 클라이언트는 만들 때 받은 url/token으로만 재접속한다(`recon/05` P7). 여기서는 재접속할 때마다
//! endpoint 파일을 다시 읽어 호스트가 다시 뜬 경우(새 포트·새 토큰)도 따라간다.
//!
//! 순서 보장: 링 이벤트(`generation`, `seq`가 있는 프레임)는 커서로 중복을 버리고 빈 구간을 [`Item::Gap`]으로 알린다.
//! 스트림 프레임(`seq` 없음)은 원본이 재생해 주지 않으므로 끊긴 동안의 것은 사라진다. 확정된 내용은 `message_end` 등으로 온다.
//!
//! 미구현: `gap`의 `resyncQueries` 실행, 제어 명령의 불확실 상태(`uncertain_after_send`) 처리.

use crate::{Client, Endpoint, SdkError, discover};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 마지막으로 받은 링 이벤트의 위치.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub generation: u64,
    pub seq: u64,
}

/// 처리 완료한 위치를 파일에 남겨 add-on이 재시작돼도 이어받게 한다.
///
/// 받는 쪽이 항목을 끝까지 처리한 뒤 [`CursorStore::save`]를 부른다(적어도 한 번 전달: 처리 뒤 저장 전에 죽으면 그 항목을 다시 받는다).
/// 파일은 `{"sessionId","generation","seq"}` 한 줄이고 0600, 임시 파일에 쓴 뒤 이름을 바꿔 넣는다.
pub struct CursorStore {
    path: PathBuf,
    session_id: String,
}

impl CursorStore {
    pub fn new(path: &Path, session_id: &str) -> CursorStore {
        CursorStore { path: path.to_path_buf(), session_id: session_id.to_string() }
    }

    /// 저장된 위치. 파일이 없거나, 깨졌거나, 다른 세션 것이면 `None`.
    pub fn load(&self) -> Option<Cursor> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        if v.get("sessionId").and_then(Value::as_str) != Some(self.session_id.as_str()) {
            return None;
        }
        Some(Cursor { generation: u64_field(&v, "generation")?, seq: u64_field(&v, "seq")? })
    }

    pub fn save(&self, cursor: Cursor) -> std::io::Result<()> {
        use std::io::Write;
        let tmp = self.path.with_extension(format!("tmp-{}", std::process::id()));
        let body = serde_json::json!({"sessionId": self.session_id, "generation": cursor.generation, "seq": cursor.seq}).to_string();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options.open(&tmp).and_then(|mut f| {
            f.write_all(body.as_bytes())?;
            f.sync_all()
        });
        if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, &self.path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }
}

/// 빈 구간이 생긴 이유.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapReason {
    /// 호스트가 다시 떠서 세대가 바뀌었다. 이전 세대의 뒤쪽 이벤트는 받을 수 없다.
    GenerationReset,
    /// 같은 세대 안에서 번호가 건너뛰었다(링에서 밀려났거나 호스트가 알려 줌).
    SequenceGap,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// 위치가 있는 수명주기 이벤트(`agent_start`, `turn_end` 등). 중복 없이 순서대로 온다.
    Ring { cursor: Cursor, frame: Value },
    /// 위치 없는 스트림 프레임(`message_update`, `message_end`, 도구 실행 등).
    Stream { frame: Value },
    /// 이 지점에서 이벤트가 빠졌다. 받는 쪽은 상태를 다시 조회해야 한다.
    Gap { reason: GapReason, before: Option<Cursor>, after: Cursor },
    /// 새 연결이 맺어졌다(처음 포함).
    Connected { connection_id: String },
    /// 이 연결에서 놓친 이벤트의 재생이 끝났다. [`Item::Connected`]와 이 항목 사이의 [`Item::Ring`]은 지난 일이고, 뒤에 오는 것은 지금 일어나는 일이다.
    CaughtUp,
    /// 연결이 끊겼다. 다음 `next` 호출이 다시 붙는다.
    Disconnected,
}

/// 재접속 간격: 250 ms에서 두 배씩, 2초 상한.
const BACKOFF_START: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(2);

pub struct Follower {
    cwd: PathBuf,
    session_id: String,
    capabilities: Vec<String>,
    client: Option<Client>,
    cursor: Option<Cursor>,
    queue: VecDeque<Item>,
    backoff: Duration,
    retry_at: Option<Instant>,
    pending_replay: Option<String>,
}

fn u64_field(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

impl Follower {
    /// `cwd`의 세션 `session_id`를 따라간다. 연결은 첫 `next` 호출에서 맺는다.
    pub fn new(cwd: &Path, session_id: &str, capabilities: &[&str]) -> Follower {
        Follower {
            cwd: cwd.to_path_buf(),
            session_id: session_id.to_string(),
            capabilities: capabilities.iter().map(|c| (*c).to_string()).collect(),
            client: None,
            cursor: None,
            queue: VecDeque::new(),
            backoff: BACKOFF_START,
            retry_at: None,
            pending_replay: None,
        }
    }

    /// 이전 실행에서 저장해 둔 위치부터 이어받는다.
    pub fn resume_from(mut self, cursor: Cursor) -> Follower {
        self.cursor = Some(cursor);
        self
    }

    pub fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }

    fn endpoint(&self) -> Option<Endpoint> {
        discover(&self.cwd).0.into_iter().find(|e| e.session_id == self.session_id)
    }

    /// 호스트가 사라졌는지: endpoint 파일이 없거나 그 pid가 죽었다.
    pub fn host_gone(&self) -> bool {
        self.endpoint().is_none_or(|e| !e.host_alive())
    }

    fn connect(&mut self, timeout: Duration) -> Result<(), SdkError> {
        let endpoint = self.endpoint().ok_or_else(|| SdkError::Connect("세션 endpoint가 없습니다".into()))?;
        let caps: Vec<&str> = self.capabilities.iter().map(String::as_str).collect();
        let mut client = Client::connect(&endpoint, &caps, timeout)?;
        let id = client.request_replay(self.cursor.map(|c| c.generation), self.cursor.map(|c| c.seq))?;
        self.queue.push_back(Item::Connected { connection_id: client.host_hello().connection_id.clone() });
        self.pending_replay = Some(id);
        self.client = Some(client);
        self.backoff = BACKOFF_START;
        self.retry_at = None;
        Ok(())
    }

    /// 링 이벤트 하나를 커서에 맞춰 넣는다. 중복은 버리고 빈 구간은 알린다.
    fn accept_ring(&mut self, frame: Value) {
        let (Some(generation), Some(seq)) = (u64_field(&frame, "generation"), u64_field(&frame, "seq")) else {
            self.queue.push_back(Item::Stream { frame });
            return;
        };
        let at = Cursor { generation, seq };
        match self.cursor {
            Some(c) if c.generation == generation && seq <= c.seq => return,
            Some(c) if c.generation != generation => self.queue.push_back(Item::Gap { reason: GapReason::GenerationReset, before: Some(c), after: at }),
            Some(c) if seq > c.seq + 1 => self.queue.push_back(Item::Gap { reason: GapReason::SequenceGap, before: Some(c), after: at }),
            _ => {}
        }
        self.cursor = Some(at);
        self.queue.push_back(Item::Ring { cursor: at, frame });
    }

    fn accept(&mut self, frame: Value) {
        match frame.get("type").and_then(Value::as_str) {
            Some("event_replay_result") if frame.get("id").and_then(Value::as_str) == self.pending_replay.as_deref() => {
                self.pending_replay = None;
                // 호스트가 알려 준 빈 구간. 세대가 바뀐 경우는 아래 이벤트·커서 비교에서도 잡힌다.
                let host_gap = frame.get("gap").filter(|g| !g.is_null()).is_some();
                let events: Vec<Value> = frame.get("events").and_then(Value::as_array).cloned().unwrap_or_default();
                let before = self.cursor;
                let queued = self.queue.len();
                for e in events {
                    self.accept_ring(e);
                }
                let end = match (u64_field(&frame, "generation"), u64_field(&frame, "lastSeq")) {
                    (Some(generation), Some(seq)) => Some(Cursor { generation, seq }),
                    _ => None,
                };
                let already_reported = self.queue.iter().skip(queued).any(|i| matches!(i, Item::Gap { .. }));
                if let Some(end) = end {
                    let reset = before.is_some_and(|b| b.generation != end.generation);
                    if (host_gap || reset) && !already_reported {
                        let reason = if reset { GapReason::GenerationReset } else { GapReason::SequenceGap };
                        self.queue.push_back(Item::Gap { reason, before, after: end });
                    }
                    // 재생할 것이 없어도 호스트의 현재 위치를 커서로 삼는다.
                    if self.cursor.is_none_or(|c| c.generation != end.generation || c.seq < end.seq) {
                        self.cursor = Some(end);
                    }
                }
                self.queue.push_back(Item::CaughtUp);
            }
            Some("event") => self.accept_ring(frame),
            _ => self.queue.push_back(Item::Stream { frame }),
        }
    }

    /// 다음 항목. `timeout` 안에 아무것도 없으면 `Ok(None)`. 끊기면 [`Item::Disconnected`]를 내고 다음 호출에서 간격을 두고 다시 붙는다.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Item>, SdkError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(item) = self.queue.pop_front() {
                return Ok(Some(item));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            if self.client.is_none() {
                if let Some(at) = self.retry_at {
                    let wait = at.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        std::thread::sleep(wait.min(left));
                        continue;
                    }
                }
                if self.connect(left.min(Duration::from_secs(10))).is_err() {
                    self.retry_at = Some(Instant::now() + self.backoff);
                    self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
                }
                continue;
            }
            let read = self.client.as_mut().map(|c| c.next_frame(left));
            match read {
                Some(Ok(frame)) => self.accept(frame),
                Some(Err(SdkError::Timeout)) => return Ok(None),
                Some(Err(SdkError::Protocol(m))) => return Err(SdkError::Protocol(m)),
                Some(Err(_)) | None => {
                    self.client = None;
                    self.pending_replay = None;
                    self.retry_at = Some(Instant::now() + self.backoff);
                    self.queue.push_back(Item::Disconnected);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint_dir;
    use serde_json::json;
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use tungstenite::Message;

    /// 가짜 호스트가 재생 요청에 줄 응답과 그 뒤에 흘릴 이벤트.
    struct Replay {
        generation: u64,
        events: Vec<Value>,
        last_seq: u64,
        gap: Option<Value>,
        live: Vec<Value>,
    }

    /// 연결 한 번을 처리하는 가짜 호스트. 재생 요청을 기록하고, 정해 둔 응답과 이벤트를 보낸 뒤 끊는다.
    fn serve_once(listener: &TcpListener, replay: Replay, seen: &Sender<Value>, hold: &Receiver<()>) {
        let Replay { generation, events: replay_events, last_seq, gap, live } = replay;
        let (stream, _) = listener.accept().unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        ws.send(Message::text(json!({"type":"hello","protocolVersion":3,"connectionId":format!("c{generation}-{last_seq}"),"capabilities":[]}).to_string())).unwrap();
        loop {
            let Ok(Message::Text(t)) = ws.read() else { return };
            let v: Value = serde_json::from_str(t.as_str()).unwrap();
            if v["type"] == "event_replay" {
                let mut result = json!({"type":"event_replay_result","id":v["id"],"ok":true,"events":replay_events,"generation":generation,"lastSeq":last_seq});
                if let Some(g) = &gap {
                    result["gap"] = g.clone();
                }
                seen.send(v).unwrap();
                ws.send(Message::text(result.to_string())).unwrap();
                for e in &live {
                    ws.send(Message::text(e.to_string())).unwrap();
                }
                let _ = hold.recv();
                return; // 닫는 인사 없이 끊는다(원본 호스트와 같은 동작).
            }
        }
    }

    fn ring(generation: u64, seq: u64, kind: &str) -> Value {
        json!({"type":"event","kind":kind,"payload":{},"revision":0,"generation":generation,"seq":seq})
    }

    fn write_endpoint(cwd: &Path, port: u16) {
        let d = endpoint_dir(cwd);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("s1.json"), json!({"version":1,"sessionId":"s1","url":format!("ws://127.0.0.1:{port}/"),"token":"t","pid":std::process::id()}).to_string()).unwrap();
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gjc-follow-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn drain(f: &mut Follower, n: usize) -> Vec<Item> {
        let mut out = Vec::new();
        while out.len() < n {
            match f.next(Duration::from_secs(5)).unwrap() {
                Some(i) => out.push(i),
                None => break,
            }
        }
        out
    }

    fn kinds(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|i| match i {
                Item::Ring { cursor, frame } => format!("ring:{}:{}", frame["kind"].as_str().unwrap_or("?"), cursor.seq),
                Item::Stream { frame } => format!("stream:{}", frame["kind"].as_str().unwrap_or("?")),
                Item::Gap { reason, .. } => format!("gap:{reason:?}"),
                Item::Connected { .. } => "connected".into(),
                Item::CaughtUp => "caught_up".into(),
                Item::Disconnected => "disconnected".into(),
            })
            .collect()
    }

    #[test]
    fn 재접속하면_커서부터_이어받고_중복을_버린다() {
        let cwd = tmp("resume");
        let (seen_tx, seen_rx) = channel();
        let (hold_tx, hold_rx) = channel();
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        write_endpoint(&cwd, l1.local_addr().unwrap().port());
        let cwd2 = cwd.clone();
        let host = std::thread::spawn(move || {
            // 첫 연결: 재생 1~2, 라이브 3과 스트림 하나.
            serve_once(&l1, Replay { generation: 7, events: vec![ring(7, 1, "session_ready"), ring(7, 2, "agent_start")], last_seq: 2, gap: None, live: vec![ring(7, 3, "turn_start"), json!({"type":"event","kind":"message_update","payload":{}})] }, &seen_tx, &hold_rx);
            drop(l1);
            // 호스트가 같은 세대로 다른 포트에 다시 열린 상황: endpoint 파일이 바뀐다. 재생에 이미 본 3이 섞여 온다.
            let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
            write_endpoint(&cwd2, l2.local_addr().unwrap().port());
            serve_once(&l2, Replay { generation: 7, events: vec![ring(7, 3, "turn_start"), ring(7, 4, "turn_end")], last_seq: 4, gap: None, live: vec![ring(7, 5, "agent_end")] }, &seen_tx, &hold_rx);
        });
        let mut f = Follower::new(&cwd, "s1", &["turn_stream"]);
        let first = drain(&mut f, 6);
        assert_eq!(kinds(&first), ["connected", "ring:session_ready:1", "ring:agent_start:2", "caught_up", "ring:turn_start:3", "stream:message_update"]);
        hold_tx.send(()).unwrap();
        let second = drain(&mut f, 5);
        assert_eq!(kinds(&second), ["disconnected", "connected", "ring:turn_end:4", "caught_up", "ring:agent_end:5"], "이미 본 3은 버리고 4부터 이어져야 한다");
        assert_eq!(f.cursor(), Some(Cursor { generation: 7, seq: 5 }));
        hold_tx.send(()).unwrap();
        host.join().unwrap();
        let reqs: Vec<Value> = seen_rx.try_iter().collect();
        assert_eq!(reqs[0].get("sinceSeq"), None, "처음에는 커서 없이 요청한다");
        assert_eq!((reqs[1]["sinceGeneration"].as_u64(), reqs[1]["sinceSeq"].as_u64()), (Some(7), Some(3)), "재접속 때 마지막 위치를 보낸다");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn 세대가_바뀌거나_번호가_건너뛰면_빈_구간을_알린다() {
        let cwd = tmp("gap");
        let (seen_tx, _seen_rx) = channel();
        let (hold_tx, hold_rx) = channel();
        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        write_endpoint(&cwd, l1.local_addr().unwrap().port());
        let cwd2 = cwd.clone();
        let host = std::thread::spawn(move || {
            // 같은 세대에서 2 다음에 5가 온다.
            serve_once(&l1, Replay { generation: 7, events: vec![ring(7, 2, "agent_start")], last_seq: 2, gap: None, live: vec![ring(7, 5, "turn_end")] }, &seen_tx, &hold_rx);
            drop(l1);
            // 호스트 재시작: 새 세대, 재생할 이벤트 없음, 호스트가 gap을 알려 줌.
            let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
            write_endpoint(&cwd2, l2.local_addr().unwrap().port());
            serve_once(&l2, Replay { generation: 9, events: vec![], last_seq: 1, gap: Some(json!({"reason":"generation_reset"})), live: vec![ring(9, 2, "agent_start")] }, &seen_tx, &hold_rx);
        });
        let mut f = Follower::new(&cwd, "s1", &[]).resume_from(Cursor { generation: 7, seq: 1 });
        let first = drain(&mut f, 5);
        assert_eq!(kinds(&first), ["connected", "ring:agent_start:2", "caught_up", "gap:SequenceGap", "ring:turn_end:5"]);
        hold_tx.send(()).unwrap();
        let second = drain(&mut f, 5);
        assert_eq!(kinds(&second), ["disconnected", "connected", "gap:GenerationReset", "caught_up", "ring:agent_start:2"]);
        assert_eq!(second[2], Item::Gap { reason: GapReason::GenerationReset, before: Some(Cursor { generation: 7, seq: 5 }), after: Cursor { generation: 9, seq: 1 } });
        assert_eq!(f.cursor(), Some(Cursor { generation: 9, seq: 2 }));
        hold_tx.send(()).unwrap();
        host.join().unwrap();
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn 커서를_저장하고_같은_세션만_다시_읽는다() {
        let d = tmp("store");
        let path = d.join("cursor.json");
        let store = CursorStore::new(&path, "s1");
        assert_eq!(store.load(), None, "파일이 없으면 None");
        store.save(Cursor { generation: 7, seq: 3 }).unwrap();
        store.save(Cursor { generation: 7, seq: 4 }).unwrap();
        assert_eq!(store.load(), Some(Cursor { generation: 7, seq: 4 }));
        assert_eq!(CursorStore::new(&path, "other").load(), None, "다른 세션의 위치는 쓰지 않는다");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1, "임시 파일이 남지 않아야 한다");
        std::fs::write(&path, "{broken").unwrap();
        assert_eq!(store.load(), None, "깨진 파일은 None");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn endpoint가_없으면_기다리다_빈손으로_돌아온다() {
        let cwd = tmp("none");
        let mut f = Follower::new(&cwd, "s1", &[]);
        let t = Instant::now();
        assert_eq!(f.next(Duration::from_millis(600)).unwrap(), None);
        assert!(t.elapsed() >= Duration::from_millis(550), "시간 제한까지 재시도해야 한다");
        assert!(f.host_gone());
        let _ = std::fs::remove_dir_all(&cwd);
    }
}

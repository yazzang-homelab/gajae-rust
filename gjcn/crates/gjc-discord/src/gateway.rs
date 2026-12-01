//! 디스코드 게이트웨이(v10, JSON). DM으로 온 메시지를 받아 넘긴다.
//!
//! 프로토콜 판단은 [`Session::on_payload`]에 모아 소켓 없이 시험한다. 소켓 쪽([`run`])은 그 결정을 실행만 한다.
//!
//! 미구현: 압축 전송, 샤딩(봇 하나·DM 전용이라 필요 없다).

use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use gjc_bridge::image::Attachment;
use tungstenite::{Message, WebSocket};

/// DIRECT_MESSAGES(1<<12) | MESSAGE_CONTENT(1<<15). DM 본문은 MESSAGE_CONTENT 승인 없이도 온다.
const INTENTS: u64 = (1 << 12) | (1 << 15);

/// DM으로 받은 메시지.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    pub message_id: String,
    pub channel_id: String,
    pub author_id: String,
    pub content: String,
    /// 붙어 온 파일. 내용은 필요할 때 `source`(CDN 주소)에서 받는다.
    pub attachments: Vec<Attachment>,
}

/// `MESSAGE_CREATE`의 `attachments`를 푼다. 주소가 없는 것은 받을 수 없으므로 뺀다.
fn attachments(data: &Value) -> Vec<Attachment> {
    let text = |a: &Value, key: &str| a.get(key).and_then(Value::as_str).map(str::to_string);
    data.get("attachments").and_then(Value::as_array).into_iter().flatten().filter_map(|a| Some(Attachment { name: text(a, "filename").unwrap_or_else(|| "첨부".into()), mime: text(a, "content_type"), size: a.get("size").and_then(Value::as_u64), source: text(a, "url")? })).collect()
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// 이 프레임을 보낸다.
    Send(Value),
    /// 심장 박동 간격이 정해졌다.
    HeartbeatEvery(Duration),
    /// 받은 DM.
    Deliver(Inbound),
    /// 슬래시 명령·버튼·자동 완성(INTERACTION_CREATE의 `d`).
    Interact(Value),
    /// READY(`resumed: false`) 또는 RESUMED(`resumed: true`)를 받았다.
    Ready { resumed: bool },
    /// 연결을 끊고 다시 붙는다. `resume`이면 이어받기를 시도한다.
    Reconnect { resume: bool },
}

/// 메시지 객체(`MESSAGE_CREATE`의 `d`, REST의 메시지)에서 DM을 꺼낸다. 서버 채널 메시지(`guild_id`가 있다)와 모양이 다른 것은 `None`.
pub fn inbound(data: &Value) -> Option<Inbound> {
    if data.get("guild_id").is_some_and(|g| !g.is_null()) {
        return None;
    }
    let field = |p: &str| data.pointer(p).and_then(Value::as_str).map(str::to_string);
    Some(Inbound { message_id: field("/id")?, channel_id: field("/channel_id")?, author_id: field("/author/id")?, content: field("/content").unwrap_or_default(), attachments: attachments(data) })
}

/// 연결을 넘어 유지되는 게이트웨이 상태.
#[derive(Default)]
pub struct Session {
    token: String,
    seq: Option<u64>,
    session_id: Option<String>,
    resume_url: Option<String>,
    awaiting_ack: bool,
}

impl Session {
    pub fn new(token: &str) -> Session {
        Session { token: token.to_string(), ..Session::default() }
    }

    /// 다음 연결에서 쓸 주소. 이어받을 수 있으면 디스코드가 준 주소를 쓴다.
    pub fn connect_url(&self, default_url: &str) -> String {
        let base = match (&self.session_id, &self.resume_url) {
            (Some(_), Some(u)) => u.as_str(),
            _ => default_url,
        };
        format!("{}/?v=10&encoding=json", base.trim_end_matches('/'))
    }

    fn can_resume(&self) -> bool {
        self.session_id.is_some() && self.seq.is_some()
    }

    fn forget(&mut self) {
        self.session_id = None;
        self.resume_url = None;
        self.seq = None;
    }

    fn hello_reply(&self) -> Value {
        match (&self.session_id, self.seq) {
            (Some(id), Some(seq)) => json!({"op": 6, "d": {"token": self.token, "session_id": id, "seq": seq}}),
            _ => json!({"op": 2, "d": {"token": self.token, "intents": INTENTS, "properties": {"os": "linux", "browser": "gjc-discord", "device": "gjc-discord"}}}),
        }
    }

    pub fn heartbeat(&mut self) -> Action {
        // 앞 박동의 확인을 못 받았으면 연결이 죽은 것이다.
        if self.awaiting_ack {
            self.awaiting_ack = false;
            return Action::Reconnect { resume: self.can_resume() };
        }
        self.awaiting_ack = true;
        Action::Send(json!({"op": 1, "d": self.seq}))
    }

    /// 새 연결을 시작할 때 부른다.
    pub fn on_connect(&mut self) {
        self.awaiting_ack = false;
    }

    /// 받은 프레임 하나에 대한 결정.
    pub fn on_payload(&mut self, payload: &Value) -> Vec<Action> {
        if let Some(s) = payload.get("s").and_then(Value::as_u64) {
            self.seq = Some(s);
        }
        match payload.get("op").and_then(Value::as_u64) {
            Some(10) => {
                let interval = payload.pointer("/d/heartbeat_interval").and_then(Value::as_u64).unwrap_or(41_250);
                vec![Action::HeartbeatEvery(Duration::from_millis(interval)), Action::Send(self.hello_reply())]
            }
            Some(11) => {
                self.awaiting_ack = false;
                Vec::new()
            }
            // 서버가 박동을 바로 달라고 한다.
            Some(1) => vec![Action::Send(json!({"op": 1, "d": self.seq}))],
            Some(7) => vec![Action::Reconnect { resume: self.can_resume() }],
            Some(9) => {
                let resumable = payload.get("d").and_then(Value::as_bool).unwrap_or(false) && self.can_resume();
                if !resumable {
                    self.forget();
                }
                vec![Action::Reconnect { resume: resumable }]
            }
            Some(0) => self.on_dispatch(payload.get("t").and_then(Value::as_str).unwrap_or_default(), payload.get("d").unwrap_or(&Value::Null)),
            _ => Vec::new(),
        }
    }

    fn on_dispatch(&mut self, kind: &str, data: &Value) -> Vec<Action> {
        match kind {
            "READY" => {
                self.session_id = data.get("session_id").and_then(Value::as_str).map(str::to_string);
                self.resume_url = data.get("resume_gateway_url").and_then(Value::as_str).map(str::to_string);
                vec![Action::Ready { resumed: false }]
            }
            "RESUMED" => vec![Action::Ready { resumed: true }],
            "INTERACTION_CREATE" => vec![Action::Interact(data.clone())],
            // 서버 채널 메시지는 버린다. DM만 받는다.
            "MESSAGE_CREATE" => inbound(data).map(Action::Deliver).into_iter().collect(),
            _ => Vec::new(),
        }
    }
}

/// 게이트웨이 스레드가 밖으로 알리는 것.
pub enum Event {
    /// 붙었다. `resumed`면 앞 연결을 이어받았고(그 사이의 일을 디스코드가 다시 보내 준다), 아니면 새로 붙었다(그 사이의 일은 오지 않는다).
    Ready { resumed: bool },
    /// 연결이 끊겼다. 곧 다시 붙는다. `why`는 로그에 남길 까닭이다.
    Dropped { why: String, resume: bool },
    Message(Inbound),
    Interaction(Value),
    /// 다시 붙어도 소용없는 실패(토큰 거부 등). 스레드는 끝난다.
    Fatal(String),
}

fn set_read_timeout(ws: &WebSocket<MaybeTlsStream<TcpStream>>, timeout: Duration) {
    let tcp = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        _ => return,
    };
    let _ = tcp.set_read_timeout(Some(timeout));
}

/// 소켓 오류의 종류만 적는다(주소나 본문은 넣지 않는다).
fn kind_of(e: &tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Io(io) => format!("{:?}", io.kind()),
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => "닫힌 연결".into(),
        tungstenite::Error::Tls(_) => "TLS".into(),
        tungstenite::Error::Protocol(_) => "프로토콜 오류".into(),
        _ => "소켓 오류".into(),
    }
}

/// 다시 붙어도 소용없는 닫힘 코드(인증 실패, 잘못된 인텐트 등).
fn fatal_close(code: u16) -> bool {
    matches!(code, 4004 | 4010 | 4011 | 4012 | 4013 | 4014)
}

enum End {
    Reconnect { resume: bool, why: String },
    Fatal(String),
    /// 받는 쪽이 사라졌다.
    Stop,
}

fn one_connection(url: &str, session: &mut Session, out: &Sender<Event>) -> End {
    let mut ws = match tungstenite::connect(url) {
        Ok((ws, _)) => ws,
        Err(e) => return End::Reconnect { resume: session.can_resume(), why: format!("붙지 못했습니다({})", kind_of(&e)) },
    };
    session.on_connect();
    let mut interval: Option<Duration> = None;
    let mut next_beat = Instant::now() + Duration::from_secs(3600);
    loop {
        if interval.is_some() && Instant::now() >= next_beat {
            match session.heartbeat() {
                Action::Send(frame) => {
                    if let Err(e) = ws.send(Message::text(frame.to_string())) {
                        return End::Reconnect { resume: session.can_resume(), why: format!("박동을 보내지 못했습니다({})", kind_of(&e)) };
                    }
                }
                Action::Reconnect { resume } => return End::Reconnect { resume, why: "박동의 확인이 오지 않았습니다".into() },
                _ => {}
            }
            next_beat = Instant::now() + interval.unwrap_or(Duration::from_secs(41));
        }
        set_read_timeout(&ws, next_beat.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(50), Duration::from_secs(5)));
        let text = match ws.read() {
            Ok(Message::Text(t)) => t.as_str().to_string(),
            Ok(Message::Close(frame)) => {
                let code = frame.map_or(1000, |f| u16::from(f.code));
                if fatal_close(code) {
                    return End::Fatal(format!("게이트웨이가 연결을 거부했습니다(닫힘 코드 {code})"));
                }
                // 4007(잘못된 seq)·4009(세션 만료)는 이어받을 수 없다.
                let resume = !matches!(code, 4007 | 4009) && session.can_resume();
                if !resume {
                    session.forget();
                }
                return End::Reconnect { resume, why: format!("디스코드가 닫았습니다(닫힘 코드 {code})") };
            }
            Ok(_) => continue,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(e) => return End::Reconnect { resume: session.can_resume(), why: format!("읽다가 끊겼습니다({})", kind_of(&e)) },
        };
        let Ok(payload) = serde_json::from_str::<Value>(&text) else { continue };
        for action in session.on_payload(&payload) {
            match action {
                Action::Send(frame) => {
                    if let Err(e) = ws.send(Message::text(frame.to_string())) {
                        return End::Reconnect { resume: session.can_resume(), why: format!("보내지 못했습니다({})", kind_of(&e)) };
                    }
                }
                Action::HeartbeatEvery(d) => {
                    interval = Some(d);
                    // 첫 박동은 간격의 일부만 기다린다(문서의 지터). 프로세스마다 다르면 충분하다.
                    let jitter = f64::from(std::process::id() % 1000) / 1000.0;
                    next_beat = Instant::now() + d.mul_f64(jitter.max(0.05));
                }
                Action::Deliver(m) => {
                    if out.send(Event::Message(m)).is_err() {
                        return End::Stop;
                    }
                }
                Action::Interact(d) => {
                    if out.send(Event::Interaction(d)).is_err() {
                        return End::Stop;
                    }
                }
                Action::Ready { resumed } => {
                    if out.send(Event::Ready { resumed }).is_err() {
                        return End::Stop;
                    }
                }
                Action::Reconnect { resume } => {
                    let _ = ws.close(None);
                    // op 7 = 다시 붙으라는 요청(디스코드가 서버를 바꿀 때 보낸다), op 9 = 세션이 무효.
                    let asked = if payload.get("op").and_then(Value::as_u64) == Some(7) { "디스코드가 다시 붙으라고 했습니다" } else { "디스코드가 세션을 무효로 했습니다" };
                    return End::Reconnect { resume, why: asked.into() };
                }
            }
        }
    }
}

/// 게이트웨이에 붙어 DM을 `out`으로 넘긴다. 끊기면 간격(1초에서 두 배씩, 60초 상한)을 두고 다시 붙는다. 받는 쪽이 사라지거나 치명적 오류면 돌아온다.
pub fn run(default_url: &str, token: &str, out: &Sender<Event>) {
    let mut session = Session::new(token);
    let mut backoff = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        match one_connection(&session.connect_url(default_url), &mut session, out) {
            End::Stop => return,
            End::Fatal(message) => {
                let _ = out.send(Event::Fatal(message));
                return;
            }
            End::Reconnect { resume, why } => {
                if !resume {
                    session.forget();
                }
                if out.send(Event::Dropped { why, resume }).is_err() {
                    return;
                }
                // 한동안 잘 붙어 있었으면 간격을 처음으로 되돌린다.
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dm(id: &str, author: &str, content: &str) -> Value {
        json!({"op":0,"t":"MESSAGE_CREATE","s":5,"d":{"id":id,"channel_id":"c1","author":{"id":author},"content":content,"attachments":[]}})
    }

    #[test]
    fn 처음에는_identify_이어받을_때는_resume을_보낸다() {
        let mut s = Session::new("tok");
        let hello = json!({"op":10,"d":{"heartbeat_interval":45000}});
        let a = s.on_payload(&hello);
        assert_eq!(a[0], Action::HeartbeatEvery(Duration::from_millis(45000)));
        let Action::Send(identify) = &a[1] else { panic!("identify를 보내야 한다") };
        assert_eq!((identify["op"].as_u64(), identify["d"]["token"].as_str(), identify["d"]["intents"].as_u64()), (Some(2), Some("tok"), Some(36864)));
        assert_eq!(s.connect_url("wss://gateway.discord.gg"), "wss://gateway.discord.gg/?v=10&encoding=json");

        assert_eq!(s.on_payload(&json!({"op":0,"t":"READY","s":1,"d":{"session_id":"sess","resume_gateway_url":"wss://resume.example"}})), [Action::Ready { resumed: false }]);
        s.on_payload(&dm("m1", "u1", "hi"));
        assert_eq!(s.connect_url("wss://gateway.discord.gg"), "wss://resume.example/?v=10&encoding=json");
        let a = s.on_payload(&hello);
        assert_eq!(a[1], Action::Send(json!({"op":6,"d":{"token":"tok","session_id":"sess","seq":5}})));
    }

    #[test]
    fn 붙어_온_파일을_푼다() {
        let data = json!({"attachments": [
            {"id": "1", "filename": "화면.png", "content_type": "image/png", "size": 1234, "url": "https://cdn.discordapp.com/attachments/1/2/a.png?ex=1", "proxy_url": "https://media.discordapp.net/x"},
            {"id": "2", "filename": "메모.txt", "url": "https://cdn.discordapp.com/attachments/1/3/b.txt"},
            {"id": "3", "filename": "주소 없음.png"},
        ]});
        assert_eq!(attachments(&data), [
            Attachment { name: "화면.png".into(), mime: Some("image/png".into()), size: Some(1234), source: "https://cdn.discordapp.com/attachments/1/2/a.png?ex=1".into() },
            Attachment { name: "메모.txt".into(), mime: None, size: None, source: "https://cdn.discordapp.com/attachments/1/3/b.txt".into() },
        ]);
        assert!(attachments(&json!({})).is_empty());
    }

    #[test]
    fn dm만_넘기고_서버_메시지는_버린다() {
        let mut s = Session::new("tok");
        let a = s.on_payload(&dm("m1", "u1", "안녕"));
        assert_eq!(a, [Action::Deliver(Inbound { message_id: "m1".into(), channel_id: "c1".into(), author_id: "u1".into(), content: "안녕".into(), attachments: vec![] })]);
        let mut guild = dm("m2", "u1", "서버에서");
        guild["d"]["guild_id"] = json!("g1");
        assert!(s.on_payload(&guild).is_empty());
        assert!(s.on_payload(&json!({"op":0,"t":"TYPING_START","s":6,"d":{}})).is_empty());
    }

    #[test]
    fn 박동_확인이_없으면_다시_붙는다() {
        let mut s = Session::new("tok");
        s.on_payload(&json!({"op":0,"t":"READY","s":3,"d":{"session_id":"sess","resume_gateway_url":"wss://r"}}));
        assert_eq!(s.heartbeat(), Action::Send(json!({"op":1,"d":3})));
        s.on_payload(&json!({"op":11}));
        assert_eq!(s.heartbeat(), Action::Send(json!({"op":1,"d":3})));
        assert_eq!(s.heartbeat(), Action::Reconnect { resume: true }, "확인 없이 다음 박동 때가 되면 끊는다");
    }

    #[test]
    fn 세션이_무효가_되면_처음부터_다시_인증한다() {
        let mut s = Session::new("tok");
        s.on_payload(&json!({"op":0,"t":"READY","s":3,"d":{"session_id":"sess","resume_gateway_url":"wss://r"}}));
        assert_eq!(s.on_payload(&json!({"op":7})), [Action::Reconnect { resume: true }]);
        assert_eq!(s.on_payload(&json!({"op":9,"d":true})), [Action::Reconnect { resume: true }]);
        assert_eq!(s.on_payload(&json!({"op":9,"d":false})), [Action::Reconnect { resume: false }]);
        let a = s.on_payload(&json!({"op":10,"d":{"heartbeat_interval":1000}}));
        let Action::Send(f) = &a[1] else { panic!() };
        assert_eq!(f["op"], 2, "이어받을 정보가 지워졌으니 identify여야 한다");
        assert_eq!(s.connect_url("wss://d"), "wss://d/?v=10&encoding=json");
    }

    #[test]
    fn 인증_실패_닫힘은_치명적이다() {
        assert!(fatal_close(4004) && fatal_close(4014));
        assert!(!fatal_close(1000) && !fatal_close(4000) && !fatal_close(4009));
    }

    /// 가짜 게이트웨이(평문 ws)로 소켓 루프 전체를 돌린다: 인증 → READY → DM → 박동 → 끊김 → 이어받기 → 거부.
    #[test]
    fn 끊기면_이어받고_인증이_거부되면_끝난다() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let resume_url = url.clone();
        let server = std::thread::spawn(move || {
            let read = |ws: &mut WebSocket<TcpStream>| loop {
                if let Message::Text(t) = ws.read().unwrap() {
                    return serde_json::from_str::<Value>(t.as_str()).unwrap();
                }
            };
            let send = |ws: &mut WebSocket<TcpStream>, v: Value| ws.send(Message::text(v.to_string())).unwrap();
            let mut seen = Vec::new();

            // 첫 연결: identify를 받고 READY와 DM을 준 뒤, 박동을 한 번 받고 인사 없이 끊는다.
            let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":100}}));
            seen.push(read(&mut ws));
            send(&mut ws, json!({"op":0,"t":"READY","s":1,"d":{"session_id":"sess","resume_gateway_url":resume_url}}));
            send(&mut ws, dm("m1", "u1", "첫째"));
            send(&mut ws, json!({"op":0,"t":"INTERACTION_CREATE","s":5,"d":{"id":"i1","type":2}}));
            let beat = read(&mut ws);
            send(&mut ws, json!({"op":11}));
            seen.push(beat);
            drop(ws);

            // 둘째 연결: resume을 받고 RESUMED와 DM을 준 뒤 인증 거부(4004)로 닫는다.
            let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":100}}));
            seen.push(read(&mut ws));
            send(&mut ws, json!({"op":0,"t":"RESUMED","s":6,"d":{}}));
            let mut second = dm("m2", "u1", "둘째");
            second["s"] = json!(7);
            send(&mut ws, second);
            let frame = tungstenite::protocol::CloseFrame { code: 4004.into(), reason: "Authentication failed.".into() };
            ws.close(Some(frame)).unwrap();
            while ws.read().is_ok() {}
            seen
        });

        let (tx, rx) = std::sync::mpsc::channel();
        let client = std::thread::spawn(move || run(&url, "tok", &tx));
        let mut got = Vec::new();
        let mut fatal = None;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(20)) {
            match event {
                Event::Ready { resumed } => got.push(if resumed { "resumed" } else { "ready" }.to_string()),
                Event::Dropped { why, resume } => got.push(format!("dropped:{resume}:{}", why.split('(').next().unwrap_or_default())),
                Event::Message(m) => got.push(m.content),
                Event::Interaction(d) => got.push(format!("interaction:{}", d["id"].as_str().unwrap_or("?"))),
                Event::Fatal(message) => {
                    fatal = Some(message);
                    break;
                }
            }
        }
        assert_eq!(got, ["ready", "첫째", "interaction:i1", "dropped:true:읽다가 끊겼습니다", "resumed", "둘째"]);
        assert_eq!(fatal.as_deref(), Some("게이트웨이가 연결을 거부했습니다(닫힘 코드 4004)"));
        client.join().unwrap();
        let seen = server.join().unwrap();
        assert_eq!(seen[0]["op"], 2);
        assert_eq!(seen[1], json!({"op":1,"d":5}), "박동에는 마지막으로 받은 seq를 싣는다");
        assert_eq!(seen[2], json!({"op":6,"d":{"token":"tok","session_id":"sess","seq":5}}));
    }
}

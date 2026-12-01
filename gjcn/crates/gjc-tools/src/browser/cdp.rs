//! Chrome DevTools 프로토콜 연결(WebSocket 직접). 원본은 puppeteer-core가 하던 일의 바닥 층이다(`tools/browser/launch.ts`, `tab-worker.ts`).
//! 요청 id마다 응답을 기다리는 통로를 두고, 이벤트는 방송 통로로 흘린다.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// 프로토콜 이벤트 한 건.
#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct Cdp {
    tx: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next: AtomicU64,
    events: broadcast::Sender<Event>,
    /// 연결이 끊겼는지(브라우저가 죽었는지).
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl Cdp {
    pub async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url).await.map_err(|e| format!("CDP 연결 실패: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (events, _) = broadcast::channel(1024);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let (p2, e2, c2) = (pending.clone(), events.clone(), closed.clone());
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    let res = match v.get("error") {
                        Some(err) => Err(err.get("message").and_then(Value::as_str).unwrap_or("CDP 오류").to_string()),
                        None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    if let Some(s) = p2.lock().unwrap().remove(&id) {
                        let _ = s.send(res);
                    }
                } else if let Some(method) = v.get("method").and_then(Value::as_str) {
                    let _ = e2.send(Event {
                        method: method.to_string(),
                        params: v.get("params").cloned().unwrap_or(Value::Null),
                        session_id: v.get("sessionId").and_then(Value::as_str).map(str::to_string),
                    });
                }
            }
            c2.store(true, Ordering::SeqCst);
            for (_, s) in p2.lock().unwrap().drain() {
                let _ = s.send(Err("Connection closed.".to_string()));
            }
        });
        Ok(Self { tx, pending, next: AtomicU64::new(1), events, closed })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// 명령 하나를 보내고 응답을 기다린다. `session`이 있으면 그 대상(탭)으로 간다.
    pub async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (s, r) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, s);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(sid) = session {
            msg["sessionId"] = json!(sid);
        }
        if self.tx.send(Message::text(msg.to_string())).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("Connection closed.".to_string());
        }
        r.await.unwrap_or_else(|_| Err("Connection closed.".to_string()))
    }
}

//! 줄 단위 JSON-RPC 펌프. 원본 `pumpCoordinatorMcpStream`(server.ts 11933-12107).
//!
//! - 제어 프레임(`ping`)은 데이터 동시성 한도를 우회하므로 데이터 처리기가 꽉 차도 늘 답한다.
//! - 데이터 처리기는 최대 `max_data`개가 동시에 돌고, 넘치면 `max_queue`까지 줄을 세우며, 그것도 넘치면 `-32000 server_busy`다.
//! - 쓰기는 한 줄씩 직렬화한다. `EPIPE`면 조용히 끝나고(처리 중인 일은 마저 기다린다), 다른 쓰기 오류는 펌프 오류다.
//! - EOF나 상대 닫힘 뒤에는 처리 중인 일과 쓰기를 `drain` 동안만 기다리고, 줄 선 일은 올리지 않는다.
//! - 개행으로 끝나지 않은 마지막 조각은 버린다(원본은 완결된 줄만 처리한다). 깨진 줄·객체가 아니거나 `id`가 없는 줄은 답이 없다.

use std::collections::VecDeque;
use std::io::{BufRead, ErrorKind, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::util::js_trim;

/// 요청 하나를 처리해 응답 하나를 낸다(`handleJsonRpc`).
pub type Handler = Arc<dyn Fn(&Map<String, Value>) -> Value + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct PumpOptions {
    pub max_data: usize,
    pub max_queue: usize,
    pub drain: Duration,
}

impl Default for PumpOptions {
    /// 원본 기본값: 동시 32, 대기 256, 마무리 30초.
    fn default() -> Self {
        PumpOptions { max_data: 32, max_queue: 256, drain: Duration::from_secs(30) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Writer {
    Open,
    Closed,
}

struct State {
    active_data: usize,
    in_flight: usize,
    queue: VecDeque<Map<String, Value>>,
    draining: bool,
    writer: Writer,
    fatal: Option<std::io::Error>,
}

struct Shared<W: Write + Send> {
    state: Mutex<State>,
    settled: Condvar,
    out: Mutex<W>,
    handler: Handler,
    options: PumpOptions,
    events: Sender<Event>,
}

enum Event {
    Line(String),
    Eof,
    ReadError(std::io::Error),
    PeerClosed,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl<W: Write + Send + 'static> Shared<W> {
    /// 상대가 닫혔거나 쓰기가 깨졌다: 더 쓰지 않고 줄 선 일을 버리며 입력 읽기를 멈추게 한다.
    fn stop_writing(&self, failure: Option<std::io::Error>) {
        let mut state = lock(&self.state);
        if state.writer == Writer::Closed {
            return;
        }
        state.writer = Writer::Closed;
        state.draining = true;
        state.queue.clear();
        let fatal = failure.is_some();
        state.fatal = failure;
        drop(state);
        let _ = self.events.send(if fatal { Event::ReadError(std::io::Error::other("writer failed")) } else { Event::PeerClosed });
    }

    fn emit(&self, response: &Value) {
        let mut out = lock(&self.out);
        if lock(&self.state).writer != Writer::Open {
            return;
        }
        let line = format!("{}\n", js_json(response, None));
        match out.write_all(line.as_bytes()).and_then(|()| out.flush()) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                drop(out);
                self.stop_writing(None);
            }
            Err(e) => {
                drop(out);
                self.stop_writing(Some(e));
            }
        }
    }

    fn launch(self: &Arc<Self>, request: Map<String, Value>, control: bool) {
        lock(&self.state).in_flight += 1;
        let shared = Arc::clone(self);
        std::thread::spawn(move || {
            let id = request.get("id").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
            let response = catch_unwind(AssertUnwindSafe(|| (shared.handler)(&request)))
                .unwrap_or_else(|_| json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "coordinator_request_failed"}}));
            shared.emit(&response);
            let mut next = None;
            let mut state = lock(&shared.state);
            if !control {
                state.active_data -= 1;
                if !state.draining && state.writer == Writer::Open {
                    next = state.queue.pop_front();
                    if next.is_some() {
                        state.active_data += 1;
                    }
                }
            }
            drop(state);
            if let Some(next) = next {
                shared.launch(next, false);
            }
            lock(&shared.state).in_flight -= 1;
            shared.settled.notify_all();
        });
    }

    fn dispatch(self: &Arc<Self>, request: Map<String, Value>) {
        let mut state = lock(&self.state);
        if state.writer != Writer::Open || request.get("id").is_none_or(Value::is_null) {
            return;
        }
        if request.get("method").and_then(Value::as_str) == Some("ping") {
            drop(state);
            self.launch(request, true);
            return;
        }
        if state.active_data < self.options.max_data {
            state.active_data += 1;
            drop(state);
            self.launch(request, false);
        } else if state.queue.len() < self.options.max_queue {
            state.queue.push_back(request);
        } else {
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            drop(state);
            self.emit(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "server_busy: coordinator request queue is full"}}));
        }
    }

    /// 처리 중인 일이 끝나기를 `drain` 동안 기다린다. 시간이 넘으면 쓰기를 닫고 놓아 준다.
    fn drain(&self) {
        let deadline = Instant::now() + self.options.drain;
        let mut state = lock(&self.state);
        state.draining = true;
        state.queue.clear();
        while state.in_flight > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.writer = Writer::Closed;
                return;
            }
            state = self.settled.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// 입력이 끝나거나 상대가 닫힐 때까지 줄을 읽어 처리하고 마무리한다. 쓰기 오류(`EPIPE` 제외)나 읽기 오류는 `Err`이다.
pub fn pump<R, W>(handler: Handler, mut input: R, output: W, options: PumpOptions) -> std::io::Result<()>
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let (events, inbox) = channel();
    let shared = Arc::new(Shared {
        state: Mutex::new(State { active_data: 0, in_flight: 0, queue: VecDeque::new(), draining: false, writer: Writer::Open, fatal: None }),
        settled: Condvar::new(),
        out: Mutex::new(output),
        handler,
        options,
        events: events.clone(),
    });
    // 읽기는 막힐 수 있으므로 따로 돌리고, 끝난 뒤에도 놓아 둔다(프로세스 종료가 거둔다).
    std::thread::spawn(move || {
        loop {
            let mut raw = Vec::new();
            match input.read_until(b'\n', &mut raw) {
                Ok(0) => {
                    let _ = events.send(Event::Eof);
                    return;
                }
                Ok(_) if raw.last() == Some(&b'\n') => {
                    if events.send(Event::Line(String::from_utf8_lossy(&raw).into_owned())).is_err() {
                        return;
                    }
                }
                Ok(_) => {
                    let _ = events.send(Event::Eof);
                    return;
                }
                Err(e) => {
                    let _ = events.send(Event::ReadError(e));
                    return;
                }
            }
        }
    });
    let mut read_failure = None;
    while let Ok(event) = inbox.recv() {
        match event {
            Event::Line(line) => {
                let line = js_trim(&line);
                if line.is_empty() {
                    continue;
                }
                // 깨진 줄은 무시한다. 객체가 아닌 값은 `id`가 없으므로 어차피 답이 없다.
                if let Ok(Value::Object(request)) = serde_json::from_str::<Value>(line) {
                    shared.dispatch(request);
                }
            }
            Event::Eof | Event::PeerClosed => break,
            Event::ReadError(e) => {
                if lock(&shared.state).fatal.is_none() {
                    read_failure = Some(e);
                }
                break;
            }
        }
    }
    shared.drain();
    if let Some(e) = lock(&shared.state).fatal.take() {
        return Err(e);
    }
    read_failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Read};
    use std::sync::mpsc::{Receiver, Sender};

    struct Feed(Receiver<Vec<u8>>, Vec<u8>);
    impl Read for Feed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(chunk) => self.1 = chunk,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Sink {
        fn lines(&self) -> Vec<Value> {
            String::from_utf8(lock(&self.0).clone()).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        }
        fn wait_for(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.lines().len() < count {
                assert!(Instant::now() < deadline, "응답 {count}개를 기다리다 시간 초과: {:?}", self.lines());
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// `method`가 `block`이면 `gate`가 열릴 때까지 막히는 시험용 처리기.
    fn gated_handler(gate: Arc<(Mutex<bool>, Condvar)>) -> Handler {
        Arc::new(move |request| {
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            match request.get("method").and_then(Value::as_str) {
                Some("block") => {
                    let (flag, cv) = &*gate;
                    let mut open = lock(flag);
                    while !*open {
                        open = cv.wait(open).unwrap_or_else(|e| e.into_inner());
                    }
                    json!({"jsonrpc": "2.0", "id": id, "result": "done"})
                }
                Some("panic") => panic!("시험용"),
                Some("ping") => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                _ => json!({"jsonrpc": "2.0", "id": id, "result": "quick"}),
            }
        })
    }

    fn start(handler: Handler, options: PumpOptions) -> (Sender<Vec<u8>>, Sink, std::thread::JoinHandle<std::io::Result<()>>) {
        let (tx, rx) = channel();
        let sink = Sink::default();
        let out = sink.clone();
        let join = std::thread::spawn(move || pump(handler, BufReader::new(Feed(rx, Vec::new())), out, options));
        (tx, sink, join)
    }

    fn send(tx: &Sender<Vec<u8>>, line: &str) {
        tx.send(format!("{line}\n").into_bytes()).unwrap();
    }

    #[test]
    fn overflow_is_server_busy_and_ping_bypasses_the_cap() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let options = PumpOptions { max_data: 1, max_queue: 1, drain: Duration::from_secs(5) };
        let (tx, sink, join) = start(gated_handler(Arc::clone(&gate)), options);
        send(&tx, r#"{"id":1,"method":"block"}"#); // 실행 중
        send(&tx, r#"{"id":2,"method":"block"}"#); // 대기
        send(&tx, r#"{"id":3,"method":"block"}"#); // 넘침
        sink.wait_for(1);
        assert_eq!(sink.lines()[0], json!({"jsonrpc": "2.0", "id": 3, "error": {"code": -32000, "message": "server_busy: coordinator request queue is full"}}));
        send(&tx, r#"{"id":4,"method":"ping"}"#);
        sink.wait_for(2);
        assert_eq!(sink.lines()[1]["id"], 4);
        {
            let (flag, cv) = &*gate;
            *lock(flag) = true;
            cv.notify_all();
        }
        sink.wait_for(4);
        drop(tx);
        join.join().unwrap().unwrap();
        let mut ids: Vec<i64> = sink.lines().iter().map(|l| l["id"].as_i64().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    #[test]
    fn notifications_malformed_and_partial_lines_get_no_answer_and_panic_is_internal_error() {
        let gate = Arc::new((Mutex::new(true), Condvar::new()));
        let (tx, sink, join) = start(gated_handler(gate), PumpOptions::default());
        for line in ["{not json", "5", "[1]", r#"{"method":"x"}"#, r#"{"id":null,"method":"x"}"#, r#"{"id":7,"method":"panic"}"#, r#"{"id":8}"#] {
            send(&tx, line);
        }
        tx.send(br#"{"id":9,"method":"x"}"#.to_vec()).unwrap(); // 개행 없는 마지막 조각
        sink.wait_for(2);
        drop(tx);
        join.join().unwrap().unwrap();
        let mut lines = sink.lines();
        lines.sort_by_key(|l| l["id"].as_i64());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32603, "message": "coordinator_request_failed"}}));
        assert_eq!(lines[1]["id"], 8);
    }

    #[test]
    fn eof_waits_for_in_flight_work_up_to_the_drain_deadline() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let options = PumpOptions { max_data: 4, max_queue: 4, drain: Duration::from_millis(300) };
        let (tx, sink, join) = start(gated_handler(Arc::clone(&gate)), options);
        send(&tx, r#"{"id":1,"method":"block"}"#);
        std::thread::sleep(Duration::from_millis(50));
        let begun = Instant::now();
        drop(tx);
        join.join().unwrap().unwrap();
        assert!(begun.elapsed() >= Duration::from_millis(250), "마무리 한도까지 기다린다");
        assert!(sink.lines().is_empty(), "한도를 넘기면 늦은 응답은 쓰지 않는다");
        let (flag, cv) = &*gate;
        *lock(flag) = true;
        cv.notify_all();
    }

    #[test]
    fn eof_lets_finished_work_write_before_exit() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (tx, sink, join) = start(gated_handler(Arc::clone(&gate)), PumpOptions::default());
        send(&tx, r#"{"id":1,"method":"block"}"#);
        drop(tx);
        std::thread::sleep(Duration::from_millis(100));
        {
            let (flag, cv) = &*gate;
            *lock(flag) = true;
            cv.notify_all();
        }
        join.join().unwrap().unwrap();
        assert_eq!(sink.lines(), vec![json!({"jsonrpc": "2.0", "id": 1, "result": "done"})]);
    }

    struct Broken(ErrorKind);
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(self.0))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn epipe_ends_quietly_and_other_write_errors_fail() {
        for (kind, ok) in [(ErrorKind::BrokenPipe, true), (ErrorKind::PermissionDenied, false)] {
            let (tx, rx) = channel();
            let handler: Handler = Arc::new(|request| json!({"jsonrpc": "2.0", "id": request["id"], "result": {}}));
            let join = std::thread::spawn(move || pump(handler, BufReader::new(Feed(rx, Vec::new())), Broken(kind), PumpOptions::default()));
            send(&tx, r#"{"id":1,"method":"ping"}"#);
            let result = join.join().unwrap();
            assert_eq!(result.is_ok(), ok, "{kind:?}");
            drop(tx);
        }
    }
}

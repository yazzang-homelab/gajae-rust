//! 모의 프로바이더: OpenAI Chat Completions SSE를 일정 간격으로 흘려보내고, 요청 도착과 델타 전송 시각을 기록한다.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 요청 `req`의 `i`번째 델타에 실리는, 화면에서 유일하게 찾을 수 있는 토큰.
pub fn token(req: usize, i: usize) -> String {
    format!("r{req}w{i:05}.")
}

/// 서브에이전트 요청 `req`의 `i`번째 델타에 실리는 토큰. 부모 턴의 토큰과 섞이지 않게 머리글자가 다르다.
pub fn sub_token(req: usize, i: usize) -> String {
    format!("s{req}w{i:05}.")
}

/// `text` 안에서 요청 `req`의 토큰 가운데 가장 큰 번호를 찾는다. 한 번 훑는다.
pub fn max_token_index(text: &str, req: usize) -> Option<usize> {
    let prefix = format!("r{req}w");
    let mut best = None;
    let mut rest = text;
    while let Some(pos) = rest.find(&prefix) {
        let after = rest.get(pos + prefix.len()..).unwrap_or_default();
        if let (Some(digits), Some(".")) = (after.get(..5), after.get(5..6))
            && let Ok(i) = digits.parse::<usize>() {
                best = best.max(Some(i));
            }
        rest = after;
    }
    best
}

#[derive(Clone)]
pub struct RequestLog {
    pub arrived: Instant,
    pub delta_sent: Vec<Instant>,
    /// 서브에이전트가 보낸 요청인지(도구 목록에 `yield`가 있다).
    pub sub: bool,
    /// 이 요청의 답을 끝까지 보냈는지.
    pub finished: bool,
}

/// 서브에이전트를 띄우는 턴의 짜임(`--subagents`).
#[derive(Clone, Copy)]
pub struct Subs {
    /// 첫 턴에 `task` 도구로 띄울 서브에이전트 수.
    pub count: usize,
    /// 서브에이전트 하나가 받는 글 조각 수. 다 받으면 `yield` 도구를 부른다.
    pub deltas: usize,
}

/// 스트림 본문의 마크다운 모양.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    /// 빈 줄 없이 이어지는 한 문단(12토큰마다 줄바꿈). marked의 setext 제목 정규식이 문단 길이의 제곱으로 느려지는 최악 사례다.
    SingleParagraph,
    /// 200토큰 주기: 문단 둘(각 40토큰, 빈 줄로 구분) → 코드 블록 60토큰 → 목록 6항목.
    Mixed,
    /// Mixed와 같은 짜임에 토큰마다 한글 낱말을 붙인다. 글이 ASCII 밖 문자를 품을 때(한국어 답)의 비용을 잰다.
    Korean,
}

impl Shape {
    /// `i`번째 토큰의 앞·뒤에 붙일 글자.
    fn around(self, i: usize) -> (&'static str, &'static str) {
        match self {
            Shape::SingleParagraph => ("", if i % 12 == 11 { "\n" } else { " " }),
            Shape::Mixed | Shape::Korean => {
                let c = i % 200;
                match c {
                    39 | 79 => ("", "\n\n"),
                    0..80 => ("", if c % 12 == 11 { "\n" } else { " " }),
                    80 => ("```text\n", " "),
                    139 => ("", "\n```\n\n"),
                    81..139 => ("", if c % 6 == 5 { "\n" } else { " " }),
                    199 => ("", "\n\n"),
                    _ => (if c.is_multiple_of(10) { "- " } else { "" }, if c % 10 == 9 { "\n" } else { " " }),
                }
            }
        }
    }
}

impl Shape {
    /// 토큰 뒤에 붙일 낱말.
    fn word(self) -> &'static str {
        match self {
            Shape::Korean => "한글낱말",
            Shape::SingleParagraph | Shape::Mixed => "",
        }
    }
}

pub struct Mock {
    port: u16,
    log: Arc<Mutex<Vec<RequestLog>>>,
    stop: Arc<AtomicBool>,
}

impl Mock {
    /// `tool_cmd`가 있으면 턴의 첫 요청(마지막 메시지가 도구 결과가 아닌 요청)에는 그 명령을 bash 도구로 부르는 답을 주고,
    /// 도구 결과가 붙어 온 다음 요청에 글 조각을 보낸다.
    ///
    /// `subs`가 있으면 부모 세션의 첫 요청에 `task` 도구(executor 에이전트 `count`개)를 부르는 답을 한 번 준다.
    /// `task`가 도구 목록에 없으면 그에 앞서 `search_tool_bm25`로 찾아 켠다.
    /// 서브에이전트의 요청에는 글 조각 `subs.deltas`개를 같은 간격으로 보낸 뒤 `yield` 도구를 부르는 답을 준다.
    /// 부모의 그 밖의 요청에는 평소처럼 글 조각을 보낸다.
    pub fn start(deltas: usize, gap: Duration, shape: Shape, tool_cmd: Option<String>, subs: Option<Subs>) -> Result<Mock, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let log: Arc<Mutex<Vec<RequestLog>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (l2, s2) = (Arc::clone(&log), Arc::clone(&stop));
        let task_issued = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if s2.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (l3, s3) = (Arc::clone(&l2), Arc::clone(&s2));
                let (tool, issued) = (tool_cmd.clone(), Arc::clone(&task_issued));
                std::thread::spawn(move || serve(conn, &l3, &s3, deltas, gap, shape, tool.as_deref(), subs, &issued));
            }
        });
        Ok(Mock { port, log, stop })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn request_count(&self) -> usize {
        self.log.lock().map_or(0, |l| l.len())
    }
    pub fn snapshot(&self) -> Vec<RequestLog> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn chunk(delta: &str, finish: Option<&str>) -> String {
    let body = serde_json::json!({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m",
        "choices": [{"index": 0, "delta": if finish.is_some() { serde_json::json!({}) } else { serde_json::json!({"content": delta}) }, "finish_reason": finish}]});
    format!("data: {body}\n\n")
}

/// 요청 본문에서 읽은 것.
struct Seen {
    /// 마지막 메시지가 도구 결과인지.
    after_tool: bool,
    /// 서브에이전트의 요청인지. 서브에이전트는 도구 목록에 `yield`가 있다(원본 `task/executor.ts:70`, `tools/yield.ts`).
    sub: bool,
    /// 도구 목록에 `task`가 있는지. 원본은 `task`를 숨겨 두고 `search_tool_bm25`로 찾았을 때 켠다(`tools/index.ts:451-474`).
    can_task: bool,
    /// 도구 목록에 `search_tool_bm25`가 있는지(제목 짓기 같은 곁가지 요청에는 없다).
    can_search: bool,
}

fn classify(body: &[u8]) -> Seen {
    let v = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
    let has = |name: &str| v.get("tools").and_then(|t| t.as_array()).is_some_and(|tools| tools.iter().any(|t| t.pointer("/function/name").and_then(|n| n.as_str()) == Some(name)));
    Seen {
        after_tool: v.get("messages").and_then(|m| m.as_array()).and_then(|m| m.last()).and_then(|m| m.get("role")).and_then(|r| r.as_str()) == Some("tool"),
        sub: has("yield"),
        can_task: has("task"),
        can_search: has("search_tool_bm25"),
    }
}

/// 도구 하나를 부르고 끝나는 답.
fn tool_call(idx: usize, name: &str, arguments: &serde_json::Value) -> String {
    let call = serde_json::json!({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m",
        "choices": [{"index": 0, "finish_reason": null, "delta": {"role": "assistant", "tool_calls": [
            {"index": 0, "id": format!("call_tb{idx}"), "type": "function", "function": {"name": name, "arguments": arguments.to_string()}}]}}]});
    format!("data: {call}\n\n{}data: [DONE]\n\n", chunk("", Some("tool_calls")))
}

#[allow(clippy::too_many_arguments)]
fn serve(conn: TcpStream, log: &Mutex<Vec<RequestLog>>, stop: &AtomicBool, deltas: usize, gap: Duration, shape: Shape, tool_cmd: Option<&str>, subs: Option<Subs>, task_issued: &AtomicBool) {
    let _ = conn.set_nodelay(true);
    let Ok(mut out) = conn.try_clone() else { return };
    let mut reader = BufReader::new(conn);
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(n) if n > 2 => {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length") {
                        length = v.trim().parse().unwrap_or(0);
                    }
            }
            _ => break,
        }
    }
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    if !first.starts_with("POST") {
        let _ = out.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        return;
    }
    let Seen { after_tool, sub, can_task, can_search } = classify(&body);
    let idx = {
        let Ok(mut l) = log.lock() else { return };
        l.push(RequestLog { arrived: Instant::now(), delta_sent: Vec::with_capacity(deltas), sub, finished: false });
        l.len() - 1
    };
    // 진단용: `TUIBENCH_DUMP`가 가리키는 폴더에 요청 본문을 남긴다.
    if let Some(dir) = std::env::var_os("TUIBENCH_DUMP") {
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("req-{idx:03}.json")), &body);
    }
    let finish = || {
        if let Ok(mut l) = log.lock()
            && let Some(r) = l.get_mut(idx) {
                r.finished = true;
            }
    };
    if out.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n").is_err() {
        return;
    }
    if let Some(command) = tool_cmd.filter(|_| !after_tool && !sub) {
        let _ = out.write_all(tool_call(idx, "bash", &serde_json::json!({"command": command, "timeout": 300})).as_bytes());
        finish();
        return;
    }
    if let Some(subs) = subs {
        if sub && after_tool {
            // `yield`의 결과가 붙어 온 요청. 원본은 `yield` 뒤에 세션을 끝내므로 보통 오지 않는다.
            let _ = out.write_all(format!("{}{}data: [DONE]\n\n", chunk("done", None), chunk("", Some("stop"))).as_bytes());
            finish();
            return;
        }
        if !sub && !can_task && can_search && !after_tool && !task_issued.load(Ordering::SeqCst) {
            // `task`가 아직 숨어 있다. 먼저 찾아서 켠다.
            let _ = out.write_all(tool_call(idx, "search_tool_bm25", &serde_json::json!({"query": "task subagent parallel", "limit": 8})).as_bytes());
            finish();
            return;
        }
        if !sub && can_task && !task_issued.swap(true, Ordering::SeqCst) {
            let tasks: Vec<serde_json::Value> = (0..subs.count)
                .map(|n| serde_json::json!({"id": format!("TbSub{n}"), "description": format!("tuibench sub {n}"), "assignment": format!("# Target\ntuibench subagent {n}. Write the text you are given and then call yield.\n# Change\nNone.\n# Acceptance\nyield is called.")}))
                .collect();
            let mut call = serde_json::json!({"agent": "executor", "tasks": tasks});
            // 원본은 넷을 넘는 묶음을 `spawnPlan` 없이는 띄우지 않는다(`task/spawn-gate.ts`).
            if subs.count > 4 {
                call["spawnPlan"] = serde_json::json!({"whyParallel": "tuibench measures concurrent subagents", "whyNotLocal": "the measurement needs them in the background",
                    "independence": "each task only writes text", "expectedReceiptShape": "one line", "maxInlineTokens": 200});
            }
            let _ = out.write_all(tool_call(idx, "task", &call).as_bytes());
            finish();
            return;
        }
    }
    let count = match subs {
        Some(subs) if sub => subs.deltas,
        _ => deltas,
    };
    for i in 0..count {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let (before, after) = shape.around(i);
        let text = format!("{before}{}{}{after}", if sub { sub_token(idx, i) } else { token(idx, i) }, shape.word());
        let sent = Instant::now();
        if out.write_all(chunk(&text, None).as_bytes()).and_then(|()| out.flush()).is_err() {
            return;
        }
        if let Ok(mut l) = log.lock()
            && let Some(r) = l.get_mut(idx) {
                r.delta_sent.push(sent);
            }
        std::thread::sleep(gap);
    }
    if sub && subs.is_some() {
        let _ = out.write_all(tool_call(idx, "yield", &serde_json::json!({"result": {"data": "done"}})).as_bytes());
    } else {
        let _ = out.write_all(format!("{}data: [DONE]\n\n", chunk("", Some("stop"))).as_bytes());
    }
    finish();
}

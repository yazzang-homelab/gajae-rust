//! SDK 트랙: 세션 호스트에 외부 클라이언트를 붙여 프레임 수·크기와 델타→클라이언트 도착 지연을 잰다.

use gjc_sdk::{CAP_TURN_STREAM, Client, SdkError, discover};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct ClientLog {
    connect_ms: f64,
    error: Option<String>,
    frames: u64,
    bytes: u64,
    max_frame: usize,
    /// i번째 모의 델타의 토큰이 처음 실린 프레임의 도착 시각.
    token_seen: Vec<Option<Instant>>,
    /// 첫 요청(잠긴 요청)의 토큰만 센다.
    request: Option<usize>,
    kinds: std::collections::BTreeMap<String, u64>,
    /// 스트림 내용이 아닌 프레임의 앞부분 표본(계약 확인용).
    samples: Vec<String>,
}

pub struct Attached {
    logs: Vec<Arc<Mutex<ClientLog>>>,
    threads: Vec<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    endpoint_found: bool,
    discovery_errors: Vec<String>,
}

fn kind_of(text: &str) -> String {
    // 큰 프레임을 통째로 파싱하지 않으려고 앞부분에서만 찾는다.
    let head = text.get(..text.len().min(400)).unwrap_or(text);
    for key in ["\"kind\":\"", "\"type\":\""] {
        if let Some(rest) = head.split_once(key).map(|(_, r)| r)
            && let Some((v, _)) = rest.split_once('"') {
                return v.to_string();
            }
    }
    "?".to_string()
}

fn run_client(mut client: Client, log: &Mutex<ClientLog>, stop: &AtomicBool) {
    let mut next = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let text = match client.next_text(Duration::from_millis(200)) {
            Ok(t) => t,
            Err(SdkError::Timeout) => continue,
            Err(e) => {
                if let Ok(mut l) = log.lock()
                    && !matches!(e, SdkError::Closed) {
                        l.error = Some(e.to_string());
                    }
                return;
            }
        };
        let at = Instant::now();
        let Ok(mut l) = log.lock() else { return };
        l.frames += 1;
        l.bytes += text.len() as u64;
        l.max_frame = l.max_frame.max(text.len());
        *l.kinds.entry(kind_of(&text)).or_insert(0) += 1;
        if l.samples.len() < 24 && !text.contains("\"kind\":\"message_update\"") {
            l.samples.push(text.chars().take(360).collect());
        }
        if l.request.is_none() {
            l.request = (0..16).find(|k| text.contains(&crate::mock::token(*k, 0)));
        }
        let Some(k) = l.request else { continue };
        // 프레임이 메시지 전체를 실을 수도, 델타만 실을 수도 있다. 가장 뒤 토큰까지를 도착으로 친다.
        // 큰 프레임은 꼬리만 본다(새 토큰은 끝에 붙는다).
        let tail_from = text.len().saturating_sub(4096);
        let tail = (tail_from..=text.len()).find_map(|i| text.get(i..)).unwrap_or(&text);
        if let Some(j) = crate::mock::max_token_index(tail, k).filter(|j| *j >= next) {
            if l.token_seen.len() <= j {
                l.token_seen.resize(j + 1, None);
            }
            for slot in l.token_seen.iter_mut().take(j + 1).skip(next) {
                *slot = Some(at);
            }
            next = j + 1;
        }
    }
    client.close();
}

/// 작업 폴더의 endpoint를 찾아 `count`개를 붙인다. 찾지 못하거나 붙지 못해도 결과에 기록만 한다.
pub fn attach(work: &Path, count: usize, stream: bool) -> Attached {
    let (found, bad) = discover(work);
    let stop = Arc::new(AtomicBool::new(false));
    let mut att = Attached { logs: Vec::new(), threads: Vec::new(), stop: Arc::clone(&stop), endpoint_found: false, discovery_errors: bad.iter().map(ToString::to_string).collect() };
    let Some(endpoint) = found.into_iter().find(gjc_sdk::Endpoint::host_alive) else { return att };
    att.endpoint_found = true;
    for _ in 0..count {
        let log = Arc::new(Mutex::new(ClientLog::default()));
        let t0 = Instant::now();
        match Client::connect(&endpoint, if stream { &[CAP_TURN_STREAM] } else { &[] }, Duration::from_secs(10)) {
            Ok(mut client) => {
                let replay = client.request_replay(None, None);
                if let Ok(mut l) = log.lock() {
                    l.connect_ms = (t0.elapsed().as_secs_f64() * 10_000.0).round() / 10.0;
                    l.error = replay.err().map(|e| e.to_string());
                }
                let (l2, s2) = (Arc::clone(&log), Arc::clone(&stop));
                att.threads.push(std::thread::spawn(move || run_client(client, &l2, &s2)));
            }
            Err(e) => {
                if let Ok(mut l) = log.lock() {
                    l.error = Some(e.to_string());
                }
            }
        }
        att.logs.push(log);
    }
    att
}

impl Attached {
    /// 연결을 닫고 결과를 낸다. `delta_sent`는 모의 서버가 각 델타를 쓴 시각이다.
    pub fn finish(self, delta_sent: &[Instant]) -> Value {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
        let clients: Vec<Value> = self
            .logs
            .iter()
            .filter_map(|l| l.lock().ok())
            .map(|l| {
                let lag: Vec<f64> = delta_sent.iter().zip(&l.token_seen).filter_map(|(s, seen)| seen.map(|t| (t.saturating_duration_since(*s).as_secs_f64() * 10_000.0).round() / 10.0)).collect();
                let missing = delta_sent.len().saturating_sub(lag.len());
                json!({
                    "connect_ms": l.connect_ms, "error": l.error, "frames": l.frames, "bytes": l.bytes,
                    "avg_frame_bytes": l.bytes.checked_div(l.frames).unwrap_or(0), "max_frame_bytes": l.max_frame,
                    "frame_kinds": l.kinds, "frame_samples": l.samples, "delta_to_client": crate::stats(lag, missing),
                })
            })
            .collect();
        json!({"endpoint_found": self.endpoint_found, "discovery_errors": self.discovery_errors, "clients": clients})
    }
}

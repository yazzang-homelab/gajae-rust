//! 조회·제어 연산의 브로커 안쪽 시험. 시작하지 않은 브로커(게시 없음)에 `dispatch::handle_request`를 직접 부른다.
//! 색인은 진짜 `SessionIndex`로 채우고, 호스트는 `tungstenite` 서버로 흉내 낸다(같은 `idempotencyKey`는 같은 답을 준다).

use std::net::TcpListener;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use gjc_sdk_state::index::{Event, SessionIndex};
use serde_json::{Map, Value, json};
use tokio_tungstenite::tungstenite::{self, Message};

use crate::dispatch::handle_request;
use crate::ops_list::{CURSOR_TTL, MAX_CURSORS};
use crate::{Broker, BrokerSettings};

fn broker(dir: &Path) -> Arc<Broker> {
    Broker::new(BrokerSettings::new(dir))
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

async fn ask(broker: &Arc<Broker>, operation: &str, input: Value, key: Option<&str>) -> Value {
    Value::Object(handle_request(broker, operation, &obj(input), key).await)
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"].as_str().unwrap_or_else(|| panic!("오류가 아니다: {reply}"))
}

/// 색인에 세션 하나를 등록하고 endpoint 파일을 쓴다. 등록 이벤트가 파일의 mtime·파일 id를 기억한다.
struct Seed<'a> {
    dir: &'a Path,
    id: &'a str,
    cwd: &'a str,
    worktree_root: Option<&'a str>,
    port: u16,
    capability: Option<&'a str>,
    lifecycle_request_id: Option<&'a str>,
    close_capability: Option<&'a str>,
    generation: u64,
}

impl<'a> Seed<'a> {
    fn new(dir: &'a Path, id: &'a str, cwd: &'a str) -> Seed<'a> {
        Seed {
            dir,
            id,
            cwd,
            worktree_root: None,
            port: 1,
            capability: Some("cap-1"),
            lifecycle_request_id: None,
            close_capability: None,
            generation: 5,
        }
    }

    fn register(&self) {
        let state_root = self.dir.join("state");
        let sdk = state_root.join("sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        let file = sdk.join(format!("{}.json", self.id));
        let me = std::process::id();
        std::fs::write(&file, json!({"version": 1, "sessionId": self.id, "url": format!("ws://127.0.0.1:{}/", self.port), "token": "tok", "pid": me}).to_string()).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let mtime_ms = (i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())) as f64 / 1_000_000.0;
        let mut event = Event::new();
        event.insert("type".into(), json!("host_registered"));
        event.insert("sessionId".into(), json!(self.id));
        event.insert("locator".into(), json!({"cwd": self.cwd, "worktreeRoot": self.worktree_root, "stateRoot": state_root}));
        event.insert("endpointGeneration".into(), json!(self.generation));
        event.insert("pid".into(), json!(me));
        event.insert("endpointMtimeMs".into(), json!(mtime_ms));
        event.insert("endpointFileId".into(), json!(format!("{}:{}", meta.dev(), meta.ino())));
        if let Some(capability) = self.capability {
            event.insert("abortCapability".into(), json!(capability));
        }
        if let Some(lrid) = self.lifecycle_request_id {
            event.insert("lifecycleRequestId".into(), json!(lrid));
        }
        if let Some(close_cap) = self.close_capability {
            event.insert("closeCapability".into(), json!(close_cap));
        }
        SessionIndex::new(self.dir).unwrap().append(event).unwrap();
    }
}

#[tokio::test]
async fn list_pages_through_a_snapshot_and_drops_the_cursor_at_the_end() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..5 {
        Seed::new(dir.path(), &format!("s{n}"), "/work").register();
    }
    let broker = broker(dir.path());
    let first = ask(&broker, "session.list", json!({"limit": 2}), None).await;
    assert_eq!(first["ok"], json!(true), "{first}");
    assert_eq!(first["result"]["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(first["indexSeq"], first["result"]["indexSeq"]);
    let c1 = first["result"]["continuationCursor"].as_str().unwrap().to_string();
    assert_eq!(c1.len(), 32, "base64url 24바이트");
    // 첫 쪽 뒤에 새로 등록돼도 사진은 그대로다.
    Seed::new(dir.path(), "late", "/work").register();
    let second = ask(&broker, "session.list", json!({"cursor": c1}), None).await;
    assert_eq!(second["result"]["sessions"].as_array().unwrap().len(), 2);
    let c2 = second["result"]["continuationCursor"].as_str().unwrap().to_string();
    assert_ne!(c1, c2, "다음 쪽마다 커서를 새로 낸다");
    assert_eq!(broker.query.cursor_count(), 1, "앞 커서는 대체된다");
    assert_eq!(code(&ask(&broker, "session.list", json!({"cursor": c1}), None).await), "invalid_input");
    let third = ask(&broker, "session.list", json!({"cursor": c2}), None).await;
    assert_eq!(third["result"]["sessions"].as_array().unwrap().len(), 1);
    assert!(third["result"].get("continuationCursor").is_none());
    assert_eq!(broker.query.cursor_count(), 0);
    let ids: Vec<String> = [&first, &second, &third].iter().flat_map(|p| p["result"]["sessions"].as_array().unwrap().iter().map(|s| s["sessionId"].as_str().unwrap().to_string())).collect();
    assert_eq!(ids.len(), 5);
    assert!(!ids.contains(&"late".to_string()));
    let row = &first["result"]["sessions"][0];
    assert!(row.get("abortCapability").is_none() && row.get("lifecycleRequestId").is_none());
    assert_eq!(row["endpointIncarnation"].as_str().unwrap().len(), 64);
    assert_eq!(row["live"], json!(true));
}

#[tokio::test]
async fn cursor_expires_after_fifteen_minutes() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..3 {
        Seed::new(dir.path(), &format!("s{n}"), "/work").register();
    }
    let broker = broker(dir.path());
    let start = crate::now_ms();
    broker.query.set_clock(start);
    let page = ask(&broker, "session.list", json!({"limit": 1}), None).await;
    let cursor = page["result"]["continuationCursor"].as_str().unwrap().to_string();
    broker.query.set_clock(start + CURSOR_TTL.as_millis() as u64 - 1);
    let still = ask(&broker, "session.list", json!({"cursor": cursor}), None).await;
    assert_eq!(still["ok"], json!(true), "만료 직전까지는 이어받는다: {still}");
    let next = still["result"]["continuationCursor"].as_str().unwrap().to_string();
    // 쪽을 받을 때마다 유효 시간이 새로 시작한다.
    broker.query.set_clock(start + CURSOR_TTL.as_millis() as u64 + 5);
    assert_eq!(ask(&broker, "session.list", json!({"cursor": next}), None).await["ok"], json!(true));
    let last = ask(&broker, "session.list", json!({"limit": 1}), None).await;
    let cursor = last["result"]["continuationCursor"].as_str().unwrap().to_string();
    broker.query.set_clock(start + 2 * CURSOR_TTL.as_millis() as u64 + 10);
    let expired = ask(&broker, "session.list", json!({"cursor": cursor}), None).await;
    assert_eq!((code(&expired), expired["error"]["message"].as_str().unwrap()), ("invalid_input", "cursor is expired or invalid"));
    assert_eq!(broker.query.cursor_count(), 0, "만료된 커서는 지워진다");
}

#[tokio::test]
async fn cursor_budget_evicts_the_oldest() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..2 {
        Seed::new(dir.path(), &format!("s{n}"), "/work").register();
    }
    let broker = broker(dir.path());
    let mut cursors = Vec::new();
    for _ in 0..MAX_CURSORS + 8 {
        let page = ask(&broker, "session.list", json!({"limit": 1}), None).await;
        cursors.push(page["result"]["continuationCursor"].as_str().unwrap().to_string());
    }
    assert_eq!(broker.query.cursor_count(), MAX_CURSORS);
    assert_eq!(code(&ask(&broker, "session.list", json!({"cursor": cursors[0]}), None).await), "invalid_input", "가장 오래된 것이 밀려난다");
    assert_eq!(ask(&broker, "session.list", json!({"cursor": cursors[cursors.len() - 1]}), None).await["ok"], json!(true));
}

#[tokio::test]
async fn cursor_pins_cwd_limit_and_scope() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..3 {
        Seed::new(dir.path(), &format!("s{n}"), "/work").register();
    }
    let broker = broker(dir.path());
    let page = ask(&broker, "session.list", json!({"limit": 1, "cwd": "/a"}), None).await;
    let cursor = page["result"]["continuationCursor"].as_str().unwrap().to_string();
    let reply = ask(&broker, "session.list", json!({"cursor": cursor, "cwd": "/b"}), None).await;
    assert_eq!((code(&reply), reply["error"]["message"].as_str().unwrap()), ("cwd_cursor_mismatch", "cwd must match the cursor snapshot"));
    let reply = ask(&broker, "session.list", json!({"cursor": cursor, "limit": 2}), None).await;
    assert_eq!((code(&reply), reply["error"]["message"].as_str().unwrap()), ("invalid_input", "limit must match the cursor page shape"));
    // 범위 없는 커서에 범위를 주면 어긋난다.
    let scope = json!({"version": 1, "requested": "global", "requestAnchor": {"cwd": "/tmp", "worktreeRoot": null}});
    let reply = ask(&broker, "session.list", json!({"cursor": cursor, "scope": scope}), None).await;
    assert_eq!(code(&reply), "scope_cursor_mismatch");
    // 같은 cwd와 limit는 통과한다.
    assert_eq!(ask(&broker, "session.list", json!({"cursor": cursor, "cwd": "/a", "limit": 1}), None).await["ok"], json!(true));
}

#[tokio::test]
async fn scoped_list_filters_by_worktree_and_pins_the_scope() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let (repo_s, other_s) = (repo.to_string_lossy().into_owned(), root.join("other").to_string_lossy().into_owned());
    for (id, wt) in [("in1", Some(repo_s.as_str())), ("in2", Some(repo_s.as_str())), ("out", Some(other_s.as_str())), ("none", None)] {
        let mut seed = Seed::new(&root, id, &repo_s);
        seed.worktree_root = wt;
        seed.register();
    }
    let broker = broker(&root);
    let scope = json!({"version": 1, "requested": "repo", "requestAnchor": {"cwd": repo, "worktreeRoot": repo}});
    let page = ask(&broker, "session.list", json!({"scope": scope, "limit": 1}), None).await;
    assert_eq!(page["ok"], json!(true), "{page}");
    assert_eq!(page["result"]["scope"]["resolved"], json!({"kind": "repo", "worktreeRoot": repo}));
    assert!(page["result"]["observedAt"].as_str().unwrap().ends_with('Z'));
    let cursor = page["result"]["continuationCursor"].as_str().unwrap().to_string();
    // 같은 범위는 통과, 다른 범위는 scope_cursor_mismatch.
    assert_eq!(ask(&broker, "session.list", json!({"cursor": cursor, "scope": scope}), None).await["ok"], json!(true));
    let again = ask(&broker, "session.list", json!({"limit": 1, "scope": scope}), None).await;
    let cursor = again["result"]["continuationCursor"].as_str().unwrap().to_string();
    let other = json!({"version": 1, "requested": "pwd", "requestAnchor": {"cwd": repo, "worktreeRoot": repo}});
    assert_eq!(code(&ask(&broker, "session.list", json!({"cursor": cursor, "scope": other}), None).await), "scope_cursor_mismatch");
    assert_eq!(code(&ask(&broker, "session.list", json!({"cursor": cursor, "scope": {"version": 9}}), None).await), "scope_cursor_mismatch");
    let all = ask(&broker, "session.list", json!({"scope": scope}), None).await;
    let ids: Vec<&str> = all["result"]["sessions"].as_array().unwrap().iter().map(|s| s["sessionId"].as_str().unwrap()).collect();
    assert_eq!(ids, ["in1", "in2"]);
    // 앵커가 정규 worktree와 다르면 invalid_input.
    let bad = json!({"version": 1, "requested": "repo", "requestAnchor": {"cwd": repo, "worktreeRoot": null}});
    let reply = ask(&broker, "session.list", json!({"scope": bad}), None).await;
    assert_eq!((code(&reply), reply["error"]["message"].as_str().unwrap()), ("invalid_input", "scope request anchor does not match its canonical worktree identity"));
    // resolveSessionId는 한 세션으로 좁힌다.
    let one = ask(&broker, "session.list", json!({"resolveSessionId": "out"}), None).await;
    assert_eq!(one["result"]["sessions"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn get_endpoint_checks_authority() {
    let dir = tempfile::tempdir().unwrap();
    Seed::new(dir.path(), "alive", "/work").register();
    let broker = broker(dir.path());
    let listed = ask(&broker, "session.list", json!({}), None).await;
    let incarnation = listed["result"]["sessions"][0]["endpointIncarnation"].as_str().unwrap().to_string();
    let ok = ask(&broker, "session.get_endpoint", json!({"sessionId": "alive"}), None).await;
    assert_eq!(ok["ok"], json!(true), "{ok}");
    assert_eq!(ok["result"]["token"], json!("tok"));
    // `id` 별칭도 받는다.
    assert_eq!(ask(&broker, "session.get_endpoint", json!({"id": "alive", "endpointGeneration": 5, "endpointIncarnation": incarnation}), None).await["ok"], json!(true));
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({"sessionId": "alive", "endpointGeneration": 6}), None).await), "endpoint_stale");
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({"sessionId": "alive", "endpointGeneration": 5, "endpointIncarnation": "0".repeat(64)}), None).await), "endpoint_stale");
    let missing = ask(&broker, "session.get_endpoint", json!({"sessionId": "nope"}), None).await;
    assert_eq!((code(&missing), missing["error"]["message"].as_str().unwrap()), ("resource_gone", "session is not indexed"));
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({"sessionId": "../x"}), None).await), "invalid_input");
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({}), None).await), "invalid_input");
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({"sessionId": "alive", "endpointIncarnation": "0".repeat(64)}), None).await), "invalid_input");
    // 파일이 사라지면 resource_gone, 바뀌면 endpoint_stale.
    let file = dir.path().join("state/sdk/alive.json");
    std::fs::write(&file, json!({"version": 1, "sessionId": "alive", "url": "ws://127.0.0.1:2/", "token": "other", "pid": std::process::id()}).to_string()).unwrap();
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({"sessionId": "alive"}), None).await), "endpoint_stale");
    std::fs::remove_file(&file).unwrap();
    assert_eq!(code(&ask(&broker, "session.get_endpoint", json!({"sessionId": "alive"}), None).await), "resource_gone");
}

/// 가짜 호스트: 연결마다 hello를 보내고, `control_request`를 기록한다. 같은 `idempotencyKey`에는 처음 답을 그대로 준다.
fn fake_host() -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        let mut replies: std::collections::HashMap<String, Value> = Default::default();
        while let Ok((stream, _)) = listener.accept() {
            let Ok(mut ws) = tungstenite::accept(stream) else { continue };
            ws.send(Message::text(json!({"type": "hello", "protocolVersion": 3, "connectionId": "c", "capabilities": []}).to_string())).unwrap();
            while let Ok(Message::Text(text)) = ws.read() {
                let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                if frame["type"] != "control_request" {
                    continue;
                }
                record.lock().unwrap().push(frame.clone());
                let key = frame["idempotencyKey"].as_str().unwrap_or_default().to_string();
                let n = replies.len();
                let result = replies.entry(key).or_insert_with(|| json!({"aborted": true, "n": n, "token": "leak"})).clone();
                ws.send(Message::text(json!({"type": "control_response", "id": frame["id"], "ok": true, "result": result}).to_string())).unwrap();
            }
        }
    });
    (port, seen)
}

fn abort_input(session: &str) -> Value {
    json!({"sessionId": session, "operation": "turn.abort", "confirm": true, "input": {"mode": "terminal", "operator": true}})
}

#[tokio::test]
async fn control_forwards_the_capability_and_the_same_key_gives_the_same_reply() {
    let dir = tempfile::tempdir().unwrap();
    let (port, seen) = fake_host();
    let mut seed = Seed::new(dir.path(), "alive", "/work");
    seed.port = port;
    seed.register();
    let broker = broker(dir.path());
    let a = ask(&broker, "session.control", abort_input("alive"), Some("key-1")).await;
    assert_eq!(a["ok"], json!(true), "{a}");
    assert_eq!(a["result"], json!({"aborted": true, "n": 0}), "자격 증명 필드는 응답에서 빠진다");
    let again = ask(&broker, "session.control", abort_input("alive"), Some("key-1")).await;
    assert_eq!(again, a, "같은 키는 같은 답");
    let other = ask(&broker, "session.control", abort_input("alive"), Some("key-2")).await;
    assert_eq!(other["result"]["n"], json!(1), "다른 키는 새 요청");
    let frames = seen.lock().unwrap().clone();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["operation"], json!("turn.abort"));
    assert_eq!(frames[0]["confirm"], json!(true));
    assert_eq!(frames[0]["idempotencyKey"], json!("key-1"));
    assert_eq!(frames[0]["input"], json!({"mode": "terminal", "scope": "turn", "operator": true, "__gjcBrokerAbortCapability": "cap-1"}));
    assert!(broker.query.chains.lock().unwrap().is_empty(), "줄 세우기 자리는 비워진다");
}

#[tokio::test]
async fn control_rejects_bad_requests_and_unsupported_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Seed::new(dir.path(), "plain", "/work");
    seed.capability = None;
    seed.register();
    let broker = broker(dir.path());
    let missing_key = ask(&broker, "session.control", abort_input("plain"), None).await;
    assert_eq!((code(&missing_key), missing_key["error"]["message"].as_str().unwrap()), ("invalid_input", "idempotencyKey must be a bounded non-empty string"));
    for bad in ["", "a\nb", "a\u{7f}", &"k".repeat(129)] {
        assert_eq!(code(&ask(&broker, "session.control", abort_input("plain"), Some(bad)).await), "invalid_input", "{bad:?}");
    }
    assert_eq!(ask(&broker, "session.control", abort_input("plain"), Some(&"k".repeat(128))).await["error"]["code"], json!("operator_control_unsupported"));
    let mut wrong = abort_input("plain");
    wrong["operation"] = json!("turn.steer");
    assert_eq!(ask(&broker, "session.control", wrong, Some("k")).await["error"]["message"], json!("session.control only supports turn.abort"));
    let gone = ask(&broker, "session.control", abort_input("ghost"), Some("k")).await;
    assert_eq!((code(&gone), gone["error"]["message"].as_str().unwrap()), ("resource_gone", "session endpoint record is gone"));
}

#[tokio::test]
async fn 범위_밖_수명_연산은_모르는_연산이다() {
    let dir = tempfile::tempdir().unwrap();
    let broker = broker(dir.path());
    // task.dag는 옮기지 않았다(PROGRESS 'spawn 권한' 절). session.spawn은 옮겼으므로 입력 검사가 먼저 거절한다(원본 실측: 키 없음·잘못된 입력은 invalid_input).
    assert_eq!(code(&ask(&broker, "task.dag", json!({}), Some("k")).await), "unknown_operation");
    let no_key = ask(&broker, "session.spawn", json!({}), None).await;
    assert_eq!((code(&no_key), no_key["error"]["message"].as_str().unwrap()), ("invalid_input", "idempotencyKey is required for session.spawn"));
    assert_eq!(code(&ask(&broker, "session.spawn", json!({}), Some("k")).await), "invalid_input");
    let extra = ask(&broker, "session.spawn", json!({"extra": 1}), Some("k")).await;
    assert_eq!(extra["error"]["message"], json!("session.spawn input is invalid"));
    assert_eq!(ask(&broker, "model.resolve", json!({"model": null}), None).await["result"], json!({"ok": true, "model": null}));
}

#[tokio::test]
async fn 위치_없는_삭제는_색인에_없으면_ok_있으면_terminal_uncertain이다() {
    // 원본 `broker.ts` 5785–5822: sessionPath·cwd 없이 sessionId만 준 `session.delete`는 원장에 적기 전에 가른다.
    let dir = tempfile::tempdir().unwrap();
    let broker = broker(dir.path());
    let missing = ask(&broker, "session.delete", json!({"sessionId": "nope"}), Some("kd")).await;
    assert_eq!(missing, json!({"ok": true, "result": {"sessionId": "nope"}}), "색인에 없는 세션은 지울 것이 없어 ok입니다");
    let id = "0198c3b1-5d2e-7000-8000-000000000001";
    Seed::new(dir.path(), id, "/tmp/x").register();
    let indexed = ask(&broker, "session.delete", json!({"sessionId": id}), Some("kd2")).await;
    assert_eq!((code(&indexed), indexed["error"]["message"].as_str().unwrap()), ("terminal_uncertain", "Indexed session requires durable locator authority before deletion"));
    // 위치를 주면 기존 검증 길로 간다.
    let located = ask(&broker, "session.delete", json!({"sessionId": id, "sessionPath": "/tmp/x/s.jsonl"}), Some("kd3")).await;
    assert_ne!(code(&located), "terminal_uncertain", "위치를 준 삭제는 사전 판정으로 가지 않습니다");
}

#[tokio::test]
async fn 조정자_입력은_원본_규칙으로_걸러진다() {
    // 원본 `launchInput`(lifecycle.ts 6120-6290)·`lifecycleWorktreeTarget`(1348-1361): 호스트를 띄우기 전에 거르는 입력만 본다.
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let broker = broker(dir.path());
    let key_id = "a".repeat(64);
    let counter = std::cell::Cell::new(0);
    let create = |extra: Value, op: &'static str| {
        counter.set(counter.get() + 1);
        let key = format!("k-coord-{}", counter.get());
        let mut input = obj(json!({"cwd": work.path().to_string_lossy(), "modelId": "mock/m"}));
        input.extend(obj(extra));
        let broker = broker.clone();
        async move { Value::Object(handle_request(&broker, op, &input, Some(key.as_str())).await) }
    };
    let invalid = |reply: &Value| (code(reply).to_string(), reply["error"]["message"].as_str().unwrap_or_default().to_string());
    let cases = [
        (json!({"ephemeral": "yes"}), "session.create", "ephemeral must be a boolean."),
        (json!({"ephemeral": true, "sessionId": "s"}), "session.fork", "ephemeral sessions can only be created, not forked or resumed."),
        (json!({"readiness": "later"}), "session.create", "readiness must be either immediate or deferred."),
        (json!({"readiness": "deferred", "sessionId": "s"}), "session.resume", "readiness deferred is only supported for session.create."),
        (json!({"coordinatorStateDir": "/x"}), "session.create", "Coordinator state directory, signing key, and verifier id must be supplied together as a valid target."),
        (json!({"coordinatorSidecarSigningKey": "k", "coordinatorSidecarKeyId": key_id}), "session.create", "Coordinator state directory, signing key, and verifier id must be supplied together as a valid target."),
        (json!({"coordinatorStateDir": "/x", "coordinatorSidecarSigningKey": "k", "coordinatorSidecarKeyId": "XYZ"}), "session.create", "Coordinator state directory, signing key, and verifier id must be supplied together as a valid target."),
        (json!({"worktree": "x"}), "session.create", "Lifecycle worktree target is invalid."),
        (json!({"target": {"worktree": {"enabled": false}}}), "session.create", "Lifecycle worktree target is invalid."),
    ];
    for (extra, op, message) in cases {
        let reply = create(extra.clone(), op).await;
        assert_eq!(invalid(&reply), ("invalid_input".to_string(), message.to_string()), "{extra} {op}");
    }
    // 모양이 맞는 워크트리 대상은 준비를 옮기지 않았으므로 미지원이다.
    assert_eq!(code(&create(json!({"worktree": {"enabled": true, "name": "w"}}), "session.create").await), "unavailable");
}

#[tokio::test]
async fn revise_requires_broker_owned_lifecycle_session_and_forwards_revise_capability() {
    let dir = tempfile::tempdir().unwrap();
    let (port, seen) = fake_host();

    let mut plain = Seed::new(dir.path(), "plain-s", "/work");
    plain.port = port;
    plain.register();

    let mut owned = Seed::new(dir.path(), "owned-s", "/work");
    owned.port = port;
    owned.lifecycle_request_id = Some("lrid-42");
    owned.register();

    let broker = broker(dir.path());

    // body is rejected on non-revise operations
    let bad_body = ask(&broker, "session.list", json!({"body": "oops"}), None).await;
    assert_eq!(code(&bad_body), "invalid_input");
    assert!(bad_body["error"]["message"].as_str().unwrap().contains("session.revise"));

    // sourceEntryId is rejected on non-fork operations
    let bad_source = ask(&broker, "session.list", json!({"sourceEntryId": "e1"}), None).await;
    assert_eq!(code(&bad_source), "invalid_input");

    // non-broker-owned session cannot revise
    let prohibited = ask(
        &broker,
        "session.revise",
        json!({"sessionId": "plain-s", "entryId": "e1", "action": "edit", "body": "updated"}),
        Some("rev-1"),
    )
    .await;
    assert_eq!(code(&prohibited), "operation_prohibited");

    // broker-owned session forwards __gjcBrokerReviseCapability and strips secrets
    let ok = ask(
        &broker,
        "session.revise",
        json!({"sessionId": "owned-s", "entryId": "e1", "action": "edit", "body": "updated"}),
        Some("rev-2"),
    )
    .await;
    assert_eq!(ok["ok"], json!(true), "{ok}");
    assert!(ok["result"].get("token").is_none());
    let frames = seen.lock().unwrap().clone();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["operation"], json!("session.revise"));
    assert_eq!(frames[0]["input"]["__gjcBrokerReviseCapability"], json!("lrid-42"));
    assert_eq!(frames[0]["input"]["entryId"], json!("e1"));
    assert_eq!(frames[0]["input"]["action"], json!("edit"));
    assert_eq!(frames[0]["input"]["body"], json!("updated"));
}

#[tokio::test]
async fn close_if_idle_busy_is_retryable_and_owner_close_uses_capability() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let busy_flag = Arc::new(AtomicBool::new(true));
    let busy_clone = Arc::clone(&busy_flag);
    let agent_dir = dir.path().to_path_buf();
    let endpoint_file = agent_dir.join("state/sdk/owner-s.json");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = Arc::clone(&received);
    let agent_for_server = agent_dir.clone();
    let ep_for_server = endpoint_file.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let Ok(mut ws) = tungstenite::accept(stream) else { continue };
            let _ = ws.send(Message::text(json!({"type": "hello", "protocolVersion": 3, "connectionId": "c1", "capabilities": []}).to_string()));
            while let Ok(Message::Text(text)) = ws.read() {
                let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                if frame["type"] != "control_request" {
                    continue;
                }
                rec_clone.lock().unwrap().push(frame.clone());
                if busy_clone.load(Ordering::SeqCst) {
                    let _ = ws.send(Message::text(
                        json!({"type": "control_response", "id": frame["id"], "ok": false, "error": {"code": "busy", "message": "Session is currently busy."}}).to_string(),
                    ));
                } else {
                    let _ = ws.send(Message::text(
                        json!({"type": "control_response", "id": frame["id"], "ok": true, "result": {"closed": true}}).to_string(),
                    ));
                    // Simulate owner closing the session in place: remove endpoint & unregister in index
                    let _ = std::fs::remove_file(&ep_for_server);
                    let mut ev = Event::new();
                    ev.insert("type".into(), json!("host_unregistered"));
                    ev.insert("sessionId".into(), json!("owner-s"));
                    ev.insert("locator".into(), json!({"cwd": "/work", "worktreeRoot": null, "stateRoot": agent_for_server.join("state")}));
                    ev.insert("endpointGeneration".into(), json!(5));
                    ev.insert("pid".into(), json!(std::process::id()));
                    let _ = SessionIndex::new(&agent_for_server).unwrap().append(ev);
                }
            }
        }
    });

    let mut seed = Seed::new(dir.path(), "owner-s", "/work");
    seed.port = port;
    seed.close_capability = Some("close-cap-99");
    seed.register();

    let broker = broker(dir.path());

    // Non-boolean ifIdle rejected
    let bad = ask(&broker, "session.close", json!({"sessionId": "owner-s", "ifIdle": "yes"}), Some("close-k1")).await;
    assert_eq!(code(&bad), "invalid_input");

    // First attempt while busy: returns busy, does NOT signal PID, key stays retryable
    let busy_reply = ask(&broker, "session.close", json!({"sessionId": "owner-s", "ifIdle": true}), Some("close-k2")).await;
    assert_eq!(code(&busy_reply), "busy", "{busy_reply}");

    // Flip host to idle and retry with the EXACT SAME idempotencyKey!
    busy_flag.store(false, Ordering::SeqCst);
    let ok_reply = ask(&broker, "session.close", json!({"sessionId": "owner-s", "ifIdle": true}), Some("close-k2")).await;
    assert_eq!(ok_reply["ok"], json!(true), "retryable busy refusal must allow same-key retry: {ok_reply}");

    let frames = received.lock().unwrap().clone();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["operation"], json!("session.close"));
    assert_eq!(frames[0]["input"]["ifIdle"], json!(true));
    assert_eq!(frames[0]["input"]["__gjcBrokerCloseCapability"], json!("close-cap-99"));
}

#[tokio::test]
async fn delete_respects_ownership_probe_and_retries_with_same_key_once_released() {
    use crate::ownership_probe::{OwnerProbeResult, OwnershipProbe};
    use gjc_sdk::client_controls::SessionHolder;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct ToggleProbe(Arc<AtomicBool>);
    impl OwnershipProbe for ToggleProbe {
        fn probe_session_owner(&self, _session_file: &Path) -> OwnerProbeResult {
            if self.0.load(Ordering::SeqCst) {
                OwnerProbeResult::Held(SessionHolder { surface: "tui".into(), pid: 42424 })
            } else {
                OwnerProbeResult::Free
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let held = Arc::new(AtomicBool::new(true));
    let mut settings = BrokerSettings::new(dir.path());
    settings.ownership_probe = Arc::new(ToggleProbe(Arc::clone(&held)));
    let broker = Broker::new(settings);

    let session_id = "0198c3b1-5d2e-7000-8000-000000000077";
    let session_dir = gjc_session::Paths::with_agent_dir(dir.path()).session_dir(work.path());
    std::fs::create_dir_all(&session_dir).unwrap();
    let transcript = session_dir.join(format!("{session_id}.jsonl"));
    std::fs::write(&transcript, format!("{{\"type\":\"session\",\"id\":\"{session_id}\"}}\n")).unwrap();

    let input = json!({
        "sessionId": session_id,
        "cwd": work.path().to_string_lossy(),
        "sessionPath": transcript.to_string_lossy(),
    });

    // While held: live_session with details.holder, transcript untouched
    let refused = ask(&broker, "session.delete", input.clone(), Some("del-held-1")).await;
    assert_eq!(code(&refused), "live_session", "{refused}");
    assert_eq!(refused["error"]["details"]["holder"], json!({"surface": "tui", "pid": 42424}));
    assert!(transcript.exists(), "held transcript must not be deleted");

    // Once released: SAME idempotency key succeeds and deletes transcript
    held.store(false, Ordering::SeqCst);
    let deleted = ask(&broker, "session.delete", input, Some("del-held-1")).await;
    assert_eq!(deleted["ok"], json!(true), "retry with same key must succeed after release: {deleted}");
    assert!(!transcript.exists());
}

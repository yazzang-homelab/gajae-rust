//! `gjc gc`의 세션 색인 진단·복구. 원본 `gjc-runtime/gc-runtime.ts`의 `collectSessionIndexHealth`와
//! `sdk/broker/session-index.ts`의 `#scan`(1622)·`diagnose`(1759)·`repair`(1777)·`compactEvents`(975)·`isValidSnapshot`(942)·체크섬(299).
//!
//! 색인 파일: `<agentDir>/sdk/sessions/index.jsonl`(로그), `index.snapshot.json`(스냅샷). 이벤트 체크섬은 체크섬 키를 뺀 이벤트의
//! `JSON.stringify` 결과의 sha256이다(키 순서 보존·JS 숫자 서식은 `js_json`).
//!
//! 원본과 다른 점(근거): 원본은 `withSessionIndexLock`(파일 잠금)과 프로세스 내 큐로 직렬화하고 복구 뒤 `#replayUnderLock`로 메모리 색인을 갱신한다.
//! gc 명령은 색인을 메모리에 들지 않으므로 재생은 없고, 잠금은 쓰지 않는다(브로커가 동시에 쓰는 순간의 경쟁은 원본 잠금이 막던 부분이다).

use super::config::js_json;
use super::gc::{Rec, rec};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn dir_for(agent: &Path) -> PathBuf {
    gjc_sdk_state::index::index_dir(agent)
}

struct Scan {
    status: &'static str,
    valid_prefix_seq: f64,
    snapshot_seq: f64,
    reason: Option<String>,
    snapshot_events: Vec<Value>,
    valid_log_events: Vec<Value>,
    snapshot_contents: Option<Vec<u8>>,
    log_contents: Option<Vec<u8>>,
}

/// 스캔은 공유 SDK 상태층(`gjc_sdk_state::index::scan`)이 한다. 여기서는 gc 보고용 모양으로만 바꾼다.
fn scan(agent: &Path) -> Result<Scan, String> {
    let s = gjc_sdk_state::index::scan(agent).map_err(|e| super::gc::io_message(&e.source, e.operation, &e.path.to_string_lossy()))?;
    let values = |events: Vec<gjc_sdk_state::index::Event>| events.into_iter().map(Value::Object).collect();
    Ok(Scan {
        status: s.diagnosis.status.as_str(),
        valid_prefix_seq: s.diagnosis.valid_prefix_seq,
        snapshot_seq: s.diagnosis.snapshot_seq,
        reason: s.diagnosis.reason,
        snapshot_events: values(s.snapshot_events),
        valid_log_events: values(s.valid_log_events),
        snapshot_contents: s.snapshot_contents,
        log_contents: s.log_contents,
    })
}

fn str_of(e: &Value, path: &[&str]) -> String {
    let mut cur = e;
    for p in path {
        cur = cur.get(p).unwrap_or(&Value::Null);
    }
    match cur {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => js_json(other, None),
    }
}

fn seq_of(e: &Value) -> f64 {
    e.get("indexSeq").and_then(Value::as_f64).unwrap_or(0.0)
}

/// 원본 `compactEvents`(기본 보존 정책: 30일·25,000행·tombstone `retain`). 구현은 공유 SDK 상태층에 있다.
fn compact(events: Vec<Value>) -> Vec<Value> {
    let events: Vec<gjc_sdk_state::index::Event> = events.into_iter().filter_map(|v| if let Value::Object(m) = v { Some(m) } else { None }).collect();
    let policy = gjc_sdk_state::index::RetentionPolicy::default();
    gjc_sdk_state::index::compact_events(events, &policy).into_iter().map(Value::Object).collect()
}

fn write_synced(file: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file)?;
    f.write_all(contents)?;
    f.sync_all()
}

fn replace_atomically(file: &Path, contents: &[u8]) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!("{}.{}.{}.tmp", file.display(), std::process::id(), uuid::Uuid::new_v4()));
    let result = write_synced(&tmp, contents).and_then(|()| fs::rename(&tmp, file));
    let _ = fs::remove_file(&tmp);
    result
}

fn health(scan: &Scan) -> Rec {
    let mut r = rec(vec![("status", json!(scan.status)), ("valid_prefix_seq", super::gc::num(scan.valid_prefix_seq)), ("snapshot_seq", super::gc::num(scan.snapshot_seq))]);
    if let Some(reason) = &scan.reason {
        r.insert("reason".into(), json!(reason));
    }
    r
}

/// 원본 `collectSessionIndexHealth`: 보고서의 `session_index` 객체.
pub fn collect_health(repair: bool, agent: &Path) -> Rec {
    let failed = |reason: String| {
        let mut r = rec(vec![("status", json!("repair_failed")), ("valid_prefix_seq", json!(0))]);
        r.insert("reason".into(), json!(reason));
        r
    };
    let dir = dir_for(agent);
    if !repair {
        if !dir.join("index.snapshot.json").exists() && !dir.join("index.jsonl").exists() {
            return rec(vec![("status", json!("healthy")), ("valid_prefix_seq", json!(0)), ("snapshot_seq", json!(0))]);
        }
        return match scan(agent) {
            Ok(s) => health(&s),
            Err(m) => failed(m),
        };
    }
    if let Err(e) = fs::create_dir_all(&dir) {
        return failed(super::gc::io_message(&e, "mkdir", &dir.to_string_lossy()));
    }
    let s = match scan(agent) {
        Ok(s) => s,
        Err(m) => return failed(m),
    };
    // 원본 repair 결과 → 보고: unsupported→unsupported, 복구했으면 repaired, 아니면 healthy.
    if s.status == "unsupported" {
        return health(&s);
    }
    if s.status == "healthy" {
        let mut h = health(&s);
        h.insert("status".into(), json!("healthy"));
        return h;
    }
    let outcome = (|| -> std::io::Result<String> {
        use std::os::unix::fs::DirBuilderExt;
        let base = dir.join("quarantine");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&base)?;
        let now = super::gc::now_ms();
        let q = base.join(format!("repair-{now}-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&q)?;
        if let Some(b) = &s.snapshot_contents {
            write_synced(&q.join("index.snapshot.json"), b)?;
        }
        if let Some(b) = &s.log_contents {
            write_synced(&q.join("index.jsonl"), b)?;
        }
        let mut all = s.snapshot_events.clone();
        all.extend(s.valid_log_events.clone());
        let events = compact(all);
        let snapshot = js_json(&json!({"version": 4, "indexSeq": super::gc::num(s.valid_prefix_seq), "events": events}), None);
        replace_atomically(&dir.join("index.snapshot.json"), snapshot.as_bytes())?;
        replace_atomically(&dir.join("index.jsonl"), b"")?;
        Ok(q.to_string_lossy().into_owned())
    })();
    match outcome {
        Ok(q) => {
            let mut h = health(&s);
            h.insert("status".into(), json!("repaired"));
            h.insert("quarantine_path".into(), json!(q));
            h
        }
        Err(e) => failed(e.to_string()),
    }
}

/// 원본 `collectGcSessionReferences` 2단계: 색인에 등록된 SDK 호스트의 세션 id. `Err`면 재생 실패(참조 불완전).
/// 근사: 원본은 `reduceEvents`의 투영 결과이고, 여기서는 유효한 스냅샷·로그 이벤트에서 마지막 이벤트가 `session_deleted`가 아닌 세션 id를 쓴다.
pub fn referenced_session_ids(agent: &Path) -> Result<HashSet<String>, ()> {
    let s = scan(agent).map_err(|_| ())?;
    if s.status == "unsupported" {
        return Err(());
    }
    let mut latest: HashMap<String, &Value> = HashMap::new();
    for e in s.snapshot_events.iter().chain(s.valid_log_events.iter()) {
        let sid = str_of(e, &["sessionId"]);
        if latest.get(&sid).is_none_or(|p| seq_of(e) > seq_of(p)) {
            latest.insert(sid, e);
        }
    }
    Ok(latest.into_iter().filter(|(_, e)| e.get("type").and_then(Value::as_str) != Some("session_deleted")).map(|(k, _)| k).collect())
}

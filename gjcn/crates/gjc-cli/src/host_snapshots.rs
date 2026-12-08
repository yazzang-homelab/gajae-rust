//! 호스트 조회 판의 디스크 스냅샷(`host.rs`의 자식 모듈). 원본 `sdk/host/query/revision-store.ts`의 `RevisionStore`.
//!
//! 원본 호스트는 조회마다 자원 내용을 `<상태 루트>/sdk/snapshots/<세션>/`에 적는다(`createRevision` → `#serialise`):
//! - `objects/<청크 sha256>`: 정규 JSON 바이트(4 MiB 청크, 0600).
//! - `manifests/<판 sha256>.json`: `{"chunks":[{"hash","length"}…],"index":{…}}`(0600). 색인은 배열이면 `items`, 객체면 `fields`, 그 밖은 `{}`.
//! - 디렉터리는 0700. 호스트가 끝나면(`close`) 세션 디렉터리를 통째로 지운다.
//!
//! 판 수명도 같다: 자원(`종류:id`)마다 판을 8개까지 두고, 넘으면 핀이 없는 가장 오래된 판부터 버린다(청크·매니페스트는 참조가 0일 때만 지운다).
//! 이전 판과 해시가 같으면 새로 쓴 파일 중 아무도 참조하지 않는 것만 지운다. 커서가 판을 핀하고, 커서가 풀리면 핀도 풀린다.
//!
//! 쓰기(직렬화·fsync)는 조회 응답 길을 막지 않도록 전용 스레드가 차례대로 한다(원본은 비동기 `await`). `close`·`flush`는 그 일이 끝나길 기다린다.
//!
//! 이 호스트와 다른 점: 15분 TTL 청소(`sweep`)는 하지 않는다. 일반 실수(부동소수)의 문자열은 serde_json이 낸다(JS `Number`와 지수 표기만 다르다).

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const MAX_REVISIONS_PER_RESOURCE: usize = 8;
const CHUNK_BYTES: usize = 4 * 1024 * 1024;
const STRING_INDEX_BYTES: usize = 64 * 1024;

struct Revision {
    id: u64,
    hash: String,
    manifest: String,
    chunks: Vec<String>,
    pins: usize,
}

/// 전용 스레드가 쥔 저장소 본체(원본 `RevisionStore`의 상태).
#[derive(Default)]
struct Store {
    directory: Option<PathBuf>,
    resources: HashMap<String, Vec<Revision>>,
    chunk_refs: HashMap<String, usize>,
    manifest_refs: HashMap<String, usize>,
}

/// 직렬화 결과: 판 해시, 청크(해시·길이), 매니페스트 본문.
struct Serialised {
    hash: String,
    chunks: Vec<(String, Vec<u8>)>,
    manifest: Vec<u8>,
}

/// 판의 내용으로 적을 값. 원본은 `surface` 조회의 결과를 그대로 적는다: 배열이면 배열, 아니면 값 하나(원본 `#paginate`가 `[snapshot]`으로 감싸 낸다).
/// 이 호스트는 항목 배열로만 다루므로, 값 하나를 돌려주는 자원은 감싼 한 항목을 꺼낸다.
pub(super) fn payload_of(resource: &str, items: &Value) -> Value {
    const SINGLE: [&str; 10] = ["context", "goal", "usage", "config", "metadata", "stats", "lastAssistant", "capabilities", "progress", "jobs"];
    if SINGLE.contains(&resource) {
        return items.get(0).cloned().unwrap_or(Value::Null);
    }
    items.clone()
}

impl Store {
    /// 판 하나를 만든다(원본 `createRevision`): 쓰기 전에 청크·매니페스트 참조를 먼저 잡아
    /// 동시 만료/축출이 새 파일을 지우는 ENOENT 경합을 막고, 쓰기 실패나 중복 해시 시 참조를 돌려준다.
    fn create(&mut self, kind: &str, id: &str, payload: &Value) {
        let Some(directory) = self.directory.clone() else { return };
        let serialised = serialise(payload);
        let chunks: Vec<String> = serialised.chunks.iter().map(|(hash, _)| hash.clone()).collect();
        *self.manifest_refs.entry(serialised.hash.clone()).or_insert(0) += 1;
        for chunk in &chunks {
            *self.chunk_refs.entry(chunk.clone()).or_insert(0) += 1;
        }
        if write_all(&directory, &serialised).is_err() {
            let temp = Revision { id: 0, hash: serialised.hash.clone(), manifest: serialised.hash, chunks, pins: 0 };
            release(&directory, &mut self.chunk_refs, &mut self.manifest_refs, &temp);
            return;
        }
        let key = format!("{kind}:{id}");
        let revisions = self.resources.entry(key).or_default();
        if revisions.last().is_some_and(|previous| previous.hash == serialised.hash) {
            let temp = Revision { id: 0, hash: serialised.hash.clone(), manifest: serialised.hash, chunks, pins: 0 };
            release(&directory, &mut self.chunk_refs, &mut self.manifest_refs, &temp);
            return;
        }
        let next = revisions.last().map_or(1, |previous| previous.id + 1);
        revisions.push(Revision { id: next, hash: serialised.hash.clone(), manifest: serialised.hash, chunks, pins: 0 });
        while revisions.len() > MAX_REVISIONS_PER_RESOURCE {
            let Some(at) = revisions.iter().position(|r| r.pins == 0) else { break };
            let dropped = revisions.remove(at);
            release(&directory, &mut self.chunk_refs, &mut self.manifest_refs, &dropped);
        }
    }

    /// 커서가 판을 붙든다(원본 `pin`). 판이 이미 없으면 아무 일도 없다.
    fn pin(&mut self, kind: &str, id: &str, revision: &str) {
        if let Some(found) = self.find(kind, id, revision) {
            found.pins += 1;
        }
    }

    /// 커서가 풀린다(원본 `unpin`).
    fn unpin(&mut self, kind: &str, id: &str, revision: &str) {
        if let Some(found) = self.find(kind, id, revision) {
            found.pins = found.pins.saturating_sub(1);
        }
    }

    fn find(&mut self, kind: &str, id: &str, revision: &str) -> Option<&mut Revision> {
        let wanted: u64 = revision.parse().ok()?;
        self.resources.get_mut(&format!("{kind}:{id}"))?.iter_mut().find(|r| r.id == wanted)
    }

    /// 저장소를 닫고 세션 디렉터리를 지운다(원본 `close`).
    fn close(&mut self) {
        self.resources.clear();
        self.chunk_refs.clear();
        self.manifest_refs.clear();
        if let Some(directory) = &self.directory {
            let _ = fs::remove_dir_all(directory);
        }
    }
}

enum Command {
    Create(String, String, Value),
    Pin(String, String, String),
    Unpin(String, String, String),
    /// 지금까지의 일이 끝났다고 알린다(시험용).
    #[cfg(test)]
    Sync(Sender<()>),
    /// 저장소를 닫고(디렉터리 삭제) 알린다. 닫은 뒤에도 같은 스레드가 새 판을 받을 수 있다(`session_switch`가 새 저장소를 연다).
    Close(Sender<()>),
}

/// 세션 하나의 스냅샷 저장소 핸들. 기본값은 꺼진 저장소다(상태 루트가 없으면 아무것도 쓰지 않는다).
#[derive(Default)]
pub(super) struct Snapshots {
    directory: Option<PathBuf>,
    worker: Option<(Sender<Command>, JoinHandle<()>)>,
}

impl Snapshots {
    /// 상태 루트에 묶는다(원본 `new RevisionStore(sessionId, Date.now, {storageDir: stateRoot})`).
    pub(super) fn configure(&mut self, state_root: &Path, session_id: &str) {
        self.directory = Some(state_root.join("sdk").join("snapshots").join(session_id));
    }

    /// 상태 루트가 없는 임시 세션용 소유 임시 루트(`sdk_snapshots`)로 설정한다.
    #[allow(dead_code)]
    pub(super) fn configure_temp_fallback(&mut self, session_id: &str) {
        let temp_root = gjc_session::owned_temp_root::resolve_temp_root(None, cfg!(windows));
        let template = gjc_session::owned_temp_root::owned_temp_root_template(&temp_root, gjc_session::owned_temp_root::OwnedTempRootKind::SdkSnapshots);
        self.directory = Some(PathBuf::from(format!("{}{session_id}", template.display())));
    }

    /// 전용 스레드에 일을 넘긴다. 스레드는 처음 일이 올 때 띄운다.
    fn send(&mut self, command: Command) {
        let Some(directory) = self.directory.clone() else { return };
        if self.worker.is_none() {
            let (tx, rx) = channel::<Command>();
            let spawned = std::thread::Builder::new().name("gjc-snapshots".into()).spawn(move || {
                let mut store = Store { directory: Some(directory), ..Store::default() };
                while let Ok(command) = rx.recv() {
                    match command {
                        Command::Create(kind, id, payload) => store.create(&kind, &id, &payload),
                        Command::Pin(kind, id, revision) => store.pin(&kind, &id, &revision),
                        Command::Unpin(kind, id, revision) => store.unpin(&kind, &id, &revision),
                        #[cfg(test)]
                        Command::Sync(done) => {
                            let _ = done.send(());
                        }
                        Command::Close(done) => {
                            store.close();
                            let _ = done.send(());
                        }
                    }
                }
            });
            let Ok(handle) = spawned else { return };
            self.worker = Some((tx, handle));
        }
        if let Some((tx, _)) = &self.worker {
            let _ = tx.send(command);
        }
    }

    /// 판 하나를 만든다(원본 `createRevision`). 쓰기는 뒤에서 한다.
    pub(super) fn create(&mut self, kind: &str, id: &str, payload: Value) {
        self.send(Command::Create(kind.to_string(), id.to_string(), payload));
    }

    /// 커서가 판을 붙든다(원본 `pin`).
    pub(super) fn pin(&mut self, kind: &str, id: &str, revision: &str) {
        self.send(Command::Pin(kind.to_string(), id.to_string(), revision.to_string()));
    }

    /// 커서가 풀린다(원본 `unpin`).
    pub(super) fn unpin(&mut self, kind: &str, id: &str, revision: &str) {
        self.send(Command::Unpin(kind.to_string(), id.to_string(), revision.to_string()));
    }

    /// 보낸 일이 모두 끝날 때까지 기다린다.
    #[cfg(test)]
    pub(super) fn flush(&mut self) {
        let (done, wait) = channel();
        self.send(Command::Sync(done));
        let _ = wait.recv();
    }

    /// 저장소를 닫고 세션 디렉터리를 지운다(원본 `close`). 끝날 때까지 기다린다.
    pub(super) fn close(&mut self) {
        let (done, wait) = channel();
        self.send(Command::Close(done));
        let _ = wait.recv();
    }
}

/// 판을 버릴 때: 청크·매니페스트의 참조를 하나 줄이고 0이면 파일을 지운다.
fn release(directory: &Path, chunk_refs: &mut HashMap<String, usize>, manifest_refs: &mut HashMap<String, usize>, revision: &Revision) {
    for chunk in &revision.chunks {
        let left = chunk_refs.get(chunk).copied().unwrap_or(1).saturating_sub(1);
        if left > 0 {
            chunk_refs.insert(chunk.clone(), left);
        } else {
            chunk_refs.remove(chunk);
            let _ = fs::remove_file(directory.join("objects").join(chunk));
        }
    }
    let left = manifest_refs.get(&revision.manifest).copied().unwrap_or(1).saturating_sub(1);
    if left > 0 {
        manifest_refs.insert(revision.manifest.clone(), left);
    } else {
        manifest_refs.remove(&revision.manifest);
        let _ = fs::remove_file(directory.join("manifests").join(format!("{}.json", revision.manifest)));
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `objects`·`manifests`를 0700으로 만들고(원본 `#spillDirectory`) 청크 → 매니페스트 차례로 쓴다.
fn write_all(directory: &Path, serialised: &Serialised) -> std::io::Result<()> {
    for sub in ["objects", "manifests"] {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(directory.join(sub))?;
    }
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    for (hash, data) in &serialised.chunks {
        write_atomic(&directory.join("objects").join(hash), data)?;
    }
    write_atomic(&directory.join("manifests").join(format!("{}.json", serialised.hash)), &serialised.manifest)
}

/// 원본 `#writeAtomic`: `<파일>.<pid>.<무작위>.tmp`에 0600으로 쓰고 fsync한 뒤 이름을 바꾼다.
fn write_atomic(file: &Path, data: &[u8]) -> std::io::Result<()> {
    let temporary = PathBuf::from(format!("{}.{}.{:x}.tmp", file.display(), std::process::id(), rand::random::<u64>()));
    let written = (|| {
        let mut handle = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
        handle.write_all(data)?;
        handle.sync_all()?;
        fs::rename(&temporary, file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// 원본 `#serialise`: 정규 JSON 바이트와 색인.
fn serialise(value: &Value) -> Serialised {
    let mut out: Vec<u8> = Vec::new();
    let index = match value {
        Value::Array(items) => {
            out.push(b'[');
            let mut entries = Vec::new();
            for (position, item) in items.iter().enumerate() {
                if position > 0 {
                    out.push(b',');
                }
                let start = out.len();
                let extra = encode_indexed_item(item, &mut out);
                let mut entry = Map::new();
                entry.insert("start".into(), json!(start));
                entry.insert("end".into(), json!(out.len()));
                entry.extend(extra);
                entries.push(Value::Object(entry));
            }
            out.push(b']');
            json!({"items": entries})
        }
        Value::Object(map) => {
            out.push(b'{');
            let mut fields = Map::new();
            for (position, (key, child)) in map.iter().enumerate() {
                if position > 0 {
                    out.push(b',');
                }
                encode_string(key, &mut out, false);
                out.push(b':');
                let start = out.len();
                let extra = encode_indexed_value(child, &mut out);
                fields.insert(key.clone(), field_entry(start, out.len(), extra));
            }
            out.push(b'}');
            json!({"fields": fields})
        }
        other => {
            encode(other, &mut out);
            json!({})
        }
    };
    let hash = hex_sha256(&out);
    let chunks = split_chunks(&out);
    let listing: Vec<Value> = chunks.iter().map(|(hash, data)| json!({"hash": hash, "length": data.len()})).collect();
    let manifest = serde_json::to_vec(&json!({"chunks": listing, "index": index})).unwrap_or_default();
    Serialised { hash, chunks, manifest }
}

/// 4 MiB를 넘지 않는 가장 긴 글자 경계까지 끊는다(원본 `utf8ChunkEnd`).
fn split_chunks(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let mut end = (start + CHUNK_BYTES).min(bytes.len());
        while end < bytes.len() && end > start && (bytes[end] & 0xc0) == 0x80 {
            end -= 1;
        }
        chunks.push((hex_sha256(&bytes[start..end]), bytes[start..end].to_vec()));
        start = end;
    }
    chunks
}

/// 색인 칸 하나: `{start, end, …extra}`.
fn field_entry(start: usize, end: usize, extra: Map<String, Value>) -> Value {
    let mut entry = Map::new();
    entry.insert("start".into(), json!(start));
    entry.insert("end".into(), json!(end));
    entry.extend(extra);
    Value::Object(entry)
}

/// 원본 `#encodeIndexedItem`: 객체 항목이면 칸마다 색인하고 `id`를 `entryId`로 단다. 그 밖은 색인 없이 쓴다.
fn encode_indexed_item(value: &Value, out: &mut Vec<u8>) -> Map<String, Value> {
    let mut extra = Map::new();
    let Value::Object(map) = value else {
        encode(value, out);
        return extra;
    };
    let mut fields = Map::new();
    let mut entry_id: Option<String> = None;
    out.push(b'{');
    for (position, (key, child)) in map.iter().enumerate() {
        if position > 0 {
            out.push(b',');
        }
        encode_string(key, out, false);
        out.push(b':');
        let start = out.len();
        let info = encode_indexed_value(child, out);
        fields.insert(key.clone(), field_entry(start, out.len(), info));
        if key == "id" {
            entry_id = Some(js_string(child));
        }
    }
    out.push(b'}');
    if let Some(id) = entry_id {
        extra.insert("entryId".into(), json!(id));
    }
    extra.insert("fields".into(), Value::Object(fields));
    extra
}

/// JS `String(child ?? "")`.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(|v| if v.is_null() { String::new() } else { js_string(v) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

/// 원본 `#encodeIndexedValue`: 문자열 칸만 색인 정보(`plainStringBytes`·`isString`·`stringIndex`)를 더한다.
fn encode_indexed_value(value: &Value, out: &mut Vec<u8>) -> Map<String, Value> {
    let mut extra = Map::new();
    let Value::String(text) = value else {
        encode(value, out);
        return extra;
    };
    let plain = !text.chars().any(|c| c == '"' || c == '\\' || (c as u32) < 0x20);
    if plain {
        encode_string(text, out, false);
        extra.insert("plainStringBytes".into(), json!(text.len()));
        extra.insert("isString".into(), json!(true));
    } else {
        let index = encode_string(text, out, true).unwrap_or_default();
        extra.insert("isString".into(), json!(true));
        extra.insert("stringIndex".into(), index);
    }
    extra
}

/// 원본 `#encode`: 색인 없는 정규 JSON.
fn encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Number(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::String(s) => {
            encode_string(s, out, false);
        }
        Value::Array(items) => {
            out.push(b'[');
            for (position, item) in items.iter().enumerate() {
                if position > 0 {
                    out.push(b',');
                }
                encode(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            for (position, (key, child)) in map.iter().enumerate() {
                if position > 0 {
                    out.push(b',');
                }
                encode_string(key, out, false);
                out.push(b':');
                encode(child, out);
            }
            out.push(b'}');
        }
    }
}

/// 원본 `#encodeString`: `"` `\` `\b` `\f` `\n` `\r` `\t`와 0x20 미만(`\u00xx` 소문자)만 이스케이프한다. 색인을 달라 하면 체크포인트 표를 낸다.
fn encode_string(text: &str, out: &mut Vec<u8>, want_index: bool) -> Option<Value> {
    out.push(b'"');
    let mut serialised_offset = 1usize;
    let mut byte_length = 0usize;
    let mut checkpoints: Vec<(usize, usize)> = vec![(0, serialised_offset)];
    let mut buffer = [0u8; 4];
    for c in text.chars() {
        let before = out.len();
        let decoded_len = match c {
            '"' => {
                out.extend_from_slice(b"\\\"");
                1
            }
            '\\' => {
                out.extend_from_slice(b"\\\\");
                1
            }
            '\u{8}' => {
                out.extend_from_slice(b"\\b");
                1
            }
            '\u{c}' => {
                out.extend_from_slice(b"\\f");
                1
            }
            '\n' => {
                out.extend_from_slice(b"\\n");
                1
            }
            '\r' => {
                out.extend_from_slice(b"\\r");
                1
            }
            '\t' => {
                out.extend_from_slice(b"\\t");
                1
            }
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes());
                1
            }
            c => {
                out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
                c.len_utf8()
            }
        };
        if want_index {
            serialised_offset += out.len() - before;
            byte_length += decoded_len;
            let last = checkpoints[checkpoints.len() - 1].0;
            if byte_length - last >= STRING_INDEX_BYTES {
                checkpoints.push((byte_length, serialised_offset));
            }
        }
    }
    out.push(b'"');
    if !want_index {
        return None;
    }
    if checkpoints[checkpoints.len() - 1].0 != byte_length {
        checkpoints.push((byte_length, serialised_offset));
    }
    let listing: Vec<Value> = checkpoints.iter().map(|(decoded, serialised)| json!({"decodedOffset": decoded, "serializedOffset": serialised})).collect();
    Some(json!({"byteLength": byte_length, "checkpoints": listing}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_manifest(directory: &Path, hash: &str) -> Value {
        serde_json::from_slice(&fs::read(directory.join("manifests").join(format!("{hash}.json"))).unwrap()).unwrap()
    }

    #[test]
    fn a_null_payload_spills_one_four_byte_chunk_with_an_empty_index() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Snapshots::default();
        store.configure(root.path(), "sid");
        store.create("lastAssistant", "default", Value::Null);
        store.flush();
        let directory = root.path().join("sdk/snapshots/sid");
        let hash = hex_sha256(b"null");
        assert_eq!(fs::read(directory.join("objects").join(&hash)).unwrap(), b"null");
        assert_eq!(read_manifest(&directory, &hash), json!({"chunks": [{"hash": hash, "length": 4}], "index": {}}));
        assert_eq!(fs::metadata(&directory).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(directory.join("objects").join(&hash)).unwrap().permissions().mode() & 0o777, 0o600);
        store.close();
        assert!(!directory.exists(), "닫으면 세션 디렉터리를 지운다");
    }

    #[test]
    fn array_items_and_object_fields_are_indexed_like_the_original() {
        let (_, array) = {
            let s = serialise(&json!([{"id": "a", "body": "x\"y"}, 7]));
            (s.hash.clone(), serde_json::from_slice::<Value>(&s.manifest).unwrap())
        };
        let items = array["index"]["items"].as_array().unwrap();
        assert_eq!(items[0]["entryId"], "a");
        assert_eq!(items[0]["fields"]["id"], json!({"start": 7, "end": 10, "plainStringBytes": 1, "isString": true}));
        assert_eq!(items[0]["fields"]["body"]["stringIndex"], json!({"byteLength": 3, "checkpoints": [{"decodedOffset": 0, "serializedOffset": 1}, {"decodedOffset": 3, "serializedOffset": 5}]}));
        assert_eq!(items[1], json!({"start": 26, "end": 27}));
        let object = serde_json::from_slice::<Value>(&serialise(&json!({"n": 1, "s": "t"})).manifest).unwrap();
        assert_eq!(object["index"]["fields"]["n"], json!({"start": 5, "end": 6}));
    }

    #[test]
    fn identical_revisions_leave_no_extra_files_and_the_ninth_distinct_revision_drops_the_oldest() {
        let root = tempfile::tempdir().unwrap();
        let mut store = Snapshots::default();
        store.configure(root.path(), "sid");
        let directory = root.path().join("sdk/snapshots/sid");
        store.create("usage", "default", json!({"n": 0}));
        store.create("usage", "default", json!({"n": 0}));
        store.flush();
        assert_eq!(fs::read_dir(directory.join("objects")).unwrap().count(), 1);
        for n in 1..9 {
            store.create("usage", "default", json!({"n": n}));
        }
        store.flush();
        assert_eq!(fs::read_dir(directory.join("objects")).unwrap().count(), 8, "여덟 판만 남는다");
        assert!(!directory.join("objects").join(hex_sha256(br#"{"n":0}"#)).exists());
        // 핀 된 판은 버려지지 않는다.
        store.create("pinned", "default", json!([0]));
        store.pin("pinned", "default", "1");
        for n in 1..10 {
            store.create("pinned", "default", json!([n]));
        }
        store.flush();
        assert!(directory.join("objects").join(hex_sha256(b"[0]")).exists());
    }
}

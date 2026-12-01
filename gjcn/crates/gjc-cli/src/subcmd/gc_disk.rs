//! `gjc gc --disk`(디스크 보존 축). 원본 `gjc-runtime/gc-runtime.ts` 924~2585(`collectGcDiskReport`와 다섯 표면·텍스트).
//!
//! 정책은 원본처럼 스키마 기본값(`sessions.maxAgeDays=60`·`maxTotalBytes=0`·`natives.keepVersions=2`·`backups.maxAgeDays=30`) 고정이다
//! (명령이 설정을 초기화하지 않는다; 실측). 실행 중 버전은 원본 `VERSION`인 0.20.0이다.
//!
//! 원본과 다른 점(근거):
//! - 세션 폐기: 원본은 `FileSessionStorage.deleteSessionVerified`(네이티브 정확-unlink·격리 이름 rename·관리형 범위 영수증·작업 산출물 소유자 퇴역)를 쓴다.
//!   여기서는 같은 선행 조건(읽을 수 있는 transcript, `type:"session"`·문자열 `id`·`cwd` 헤더, nlink==1)과 같은 식별자(dev·ino·nlink·size·mtimeNs·sha256) 재확인 뒤
//!   산출물 폴더(`remove_dir_all`)→transcript(`unlink`) 순으로 지운다. `taskArtifactOwner` 로케이터를 가진 transcript는 소유자 퇴역 프로토콜이 없어
//!   `task_artifact_owner_native_retirement_unsupported`로 보존한다(이 재구현은 그 로케이터를 쓰지 않는다). 관리형 영수증(`v2-*`의 고아 영수증) 발견은 하지 않는다.
//! - 디렉터리 삭제(natives·backups·산출물 항목)는 네이티브 `exactRemoveDirectoryTree` 대신 삭제 직전에 `lstat` 식별자·mtime을 다시 확인하고 `remove_dir_all`한다.
//!   트리 읽기 불가는 `measure_tree`의 `unreadable`로 미리 보존(`withheld_evidence_incomplete: tree_unreadable`)한다.
//! - 산출물 표면의 색인 잠금(`SessionIndex.withLocked`)은 잡지 않는다.

use super::gc::{Ctx, Rec, io_message, is_enoent, num, os_tmpdir, rec};
use super::gc_empty;
use super::gc_index;
use super::gc_stores;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const BLOB_GRACE_MS: f64 = DAY_MS;
const MARK_REMARK_ROUNDS: usize = 2;
const MARK_QUIESCENCE_MS: u64 = 50;
const MAX_WALK_ENTRIES: usize = 200_000;
const MAX_RENDERED: usize = 20;
const RUNNING_VERSION: &str = "0.20.0";
const SURFACES: [&str; 5] = ["sessions", "blobs", "artifacts", "natives", "backups"];

struct Policy {
    sessions_max_age_days: f64,
    sessions_max_total_bytes: f64,
    natives_keep_versions: usize,
    backups_max_age_days: f64,
}

const POLICY: Policy = Policy { sessions_max_age_days: 60.0, sessions_max_total_bytes: 0.0, natives_keep_versions: 2, backups_max_age_days: 30.0 };

struct Surface {
    name: &'static str,
    root: String,
    records: Vec<Rec>,
    declined: Option<(String, i64, f64)>,
    families: Option<Vec<(String, i64, f64)>>,
}

impl Surface {
    fn new(name: &'static str, root: &Path) -> Surface {
        Surface { name, root: root.to_string_lossy().into_owned(), records: vec![], declined: None, families: None }
    }
}

struct Evidence {
    complete: bool,
    notes: Vec<String>,
}

impl Evidence {
    fn incomplete(&mut self, note: &str) {
        self.complete = false;
        if !self.notes.iter().any(|n| n == note) {
            self.notes.push(note.to_string());
        }
    }
}

type Errors = Vec<(String, String, String)>;

fn push_err(errors: &mut Errors, surface: &str, scope: &str, message: String) {
    errors.push((surface.into(), scope.into(), message));
}

fn mtime_ms(m: &fs::Metadata) -> f64 {
    m.mtime() as f64 * 1000.0 + m.mtime_nsec() as f64 / 1_000_000.0
}

fn mtime_ns(m: &fs::Metadata) -> i128 {
    m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128
}

/// 원본 `gcDiskAgeDays`: `Math.round(x*100)/100`(반올림은 +∞ 쪽).
fn age_days(now: f64, mtime: f64) -> Value {
    let x = (now - mtime) / DAY_MS * 100.0;
    num((x + 0.5).floor() / 100.0)
}

fn new_record(surface: &str, id: &str, path: &str, bytes: f64, age: Value) -> Rec {
    rec(vec![("surface", json!(surface)), ("id", json!(id)), ("path", json!(path)), ("bytes", num(bytes)), ("age_days", age), ("action", json!("keep")), ("reason", json!(""))])
}

fn set(r: &mut Rec, key: &str, v: Value) {
    r.insert(key.into(), v);
}

fn action_of(r: &Rec) -> &str {
    r.get("action").and_then(Value::as_str).unwrap_or("")
}

fn bytes_of(r: &Rec) -> f64 {
    r.get("bytes").and_then(Value::as_f64).unwrap_or(0.0)
}

struct Tree {
    bytes: f64,
    partial: bool,
    unreadable: bool,
}

/// 원본 `measureGcDiskTree`.
fn measure_tree(root: &Path) -> Tree {
    let (mut bytes, mut visited, mut partial, mut unreadable) = (0.0, 0usize, false, false);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                if !is_enoent(&e) {
                    partial = true;
                    unreadable = true;
                }
                continue;
            }
        };
        for entry in rd.flatten() {
            visited += 1;
            let child = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                partial = true;
                continue;
            }
            if ft.is_dir() {
                stack.push(child);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if visited > MAX_WALK_ENTRIES {
                partial = true;
                continue;
            }
            match fs::symlink_metadata(&child) {
                Ok(m) => bytes += m.len() as f64,
                Err(e) => {
                    partial = true;
                    if !is_enoent(&e) {
                        unreadable = true;
                    }
                }
            }
        }
    }
    Tree { bytes, partial, unreadable }
}

struct References {
    ids: HashSet<String>,
    complete: bool,
    notes: Vec<String>,
}

/// 원본 `collectGcSessionReferences`.
fn collect_references(agent_dir: &Path) -> References {
    let mut r = References { ids: HashSet::new(), complete: true, notes: vec![] };
    let incomplete = |r: &mut References, note: &str| {
        r.complete = false;
        if !r.notes.iter().any(|n| n == note) {
            r.notes.push(note.to_string());
        }
    };
    for registry in gc_stores::list_registries() {
        if registry.error.is_some() {
            incomplete(&mut r, "harness_root_registry_unreadable");
            continue;
        }
        if !registry.session_id.is_empty() {
            r.ids.insert(registry.session_id.clone());
        }
        for (root, _) in &registry.roots {
            let dir = super::gc::path_resolve(root).join("sessions");
            match fs::read_dir(&dir) {
                Ok(rd) => r.ids.extend(rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned())),
                Err(e) if is_enoent(&e) => {}
                Err(_) => incomplete(&mut r, "harness_session_dir_unreadable"),
            }
        }
    }
    let index_dir = agent_dir.join("sdk").join("sessions");
    let mut present = false;
    for f in ["index.jsonl", "index.snapshot.json"] {
        match fs::metadata(index_dir.join(f)) {
            Ok(_) => present = true,
            Err(e) if is_enoent(&e) => {}
            Err(_) => incomplete(&mut r, "sdk_session_index_unreadable"),
        }
    }
    if present {
        match gc_index::referenced_session_ids(agent_dir) {
            Ok(ids) => r.ids.extend(ids),
            Err(()) => incomplete(&mut r, "sdk_session_index_replay_failed"),
        }
    }
    let base = std::env::var("TMPDIR").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(os_tmpdir);
    match fs::read_dir(Path::new(&base).join("gjc-local")) {
        Ok(rd) => r.ids.extend(rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned())),
        Err(e) if is_enoent(&e) => {}
        Err(_) => incomplete(&mut r, "local_root_parent_unreadable"),
    }
    r
}

#[derive(Clone)]
struct Transcript {
    session_id: String,
    path: String,
    directory: String,
    bytes: f64,
    mtime_ms: f64,
    partial: bool,
}

/// 원본 `walkGcDiskTranscripts`: 모든 관리형 transcript를 한 가지 필터로 훑는다.
fn walk_transcripts(sessions_root: &Path, surface: &str, evidence: &mut Evidence, errors: &mut Errors, visit: &mut dyn FnMut(&Path, &Path, &fs::Metadata)) {
    let root_s = sessions_root.to_string_lossy().into_owned();
    let projects = match fs::read_dir(sessions_root) {
        Ok(rd) => rd,
        Err(e) if is_enoent(&e) => return,
        Err(e) => {
            push_err(errors, surface, &root_s, io_message(&e, "scandir", &root_s));
            evidence.incomplete("sessions_root_unreadable");
            return;
        }
    };
    let mut dirs: Vec<PathBuf> = projects.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())).map(|e| e.path()).collect();
    dirs.sort();
    for directory in dirs {
        let ds = directory.to_string_lossy().into_owned();
        let files = match fs::read_dir(&directory) {
            Ok(f) => f,
            Err(e) => {
                push_err(errors, surface, &ds, io_message(&e, "scandir", &ds));
                evidence.incomplete("session_project_dir_unreadable");
                continue;
            }
        };
        let mut names: Vec<(String, bool)> = files.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink()))).collect();
        names.sort();
        for (name, is_file) in names {
            if !name.ends_with(".jsonl") || !is_file {
                continue;
            }
            let tp = directory.join(&name);
            match fs::symlink_metadata(&tp) {
                Ok(m) => visit(&tp, &directory, &m),
                Err(e) => {
                    push_err(errors, surface, &tp.to_string_lossy(), io_message(&e, "lstat", &tp.to_string_lossy()));
                    evidence.incomplete("transcript_unstattable");
                }
            }
        }
    }
}

fn discover_transcripts(sessions_root: &Path, errors: &mut Errors) -> (Vec<Transcript>, Evidence) {
    let mut evidence = Evidence { complete: true, notes: vec![] };
    let mut out = vec![];
    walk_transcripts(sessions_root, "sessions", &mut evidence, errors, &mut |tp, dir, m| {
        let ts = tp.to_string_lossy().into_owned();
        let artifacts = measure_tree(Path::new(&ts[..ts.len() - ".jsonl".len()]));
        out.push(Transcript {
            session_id: tp.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            path: ts,
            directory: dir.to_string_lossy().into_owned(),
            bytes: m.len() as f64 + artifacts.bytes,
            mtime_ms: mtime_ms(m),
            partial: artifacts.partial,
        });
    });
    (out, evidence)
}

enum Plan {
    Kept(String),
    Retirable { sha: String, dev: u64, ino: u64, nlink: u64, size: u64, mtime_ns: i128, session_id: String, cwd: String },
}

/// 첫 줄만 JSON 객체로 읽는다(원본 `parseFirstJsonlLine`).
fn first_line_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    let end = bytes.iter().position(|b| *b == b'\n').unwrap_or(bytes.len());
    let text = std::str::from_utf8(&bytes[..end]).ok()?.trim().to_string();
    if text.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(o) => Some(o),
        _ => None,
    }
}

/// 원본 `taskArtifactOwnerLocatorFromTranscriptBytes`의 존재 여부(헤더 필드 또는 `header_patch`).
fn has_task_artifact_owner(bytes: &[u8], header: &Map<String, Value>) -> bool {
    if header.get("taskArtifactOwner").is_some_and(|v| !v.is_null()) {
        return true;
    }
    if header.get("version").and_then(Value::as_f64).is_none_or(|v| v < 4.0) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes);
    text.lines().skip(1).any(|l| l.contains("header_patch") && l.contains("taskArtifactOwner"))
}

/// 원본 `planSessionRetirement`(일반 transcript 경로).
fn plan_retirement(path: &str) -> Plan {
    let bytes = match fs::File::open(path).and_then(|f| {
        let m = f.metadata()?;
        if !m.is_file() {
            return Err(std::io::Error::other(format!("Not a regular file: {path}")));
        }
        Ok((fs::read(path)?, m))
    }) {
        Ok(v) => v,
        Err(e) => return Plan::Kept(format!("transcript_unreadable: {}", if e.raw_os_error().is_some() { io_message(&e, "open", path) } else { e.to_string() })),
    };
    let (bytes, m) = bytes;
    let Some(header) = first_line_object(&bytes) else { return Plan::Kept("transcript_header_unusable".into()) };
    let (Some("session"), Some(id), Some(cwd)) = (header.get("type").and_then(Value::as_str), header.get("id").and_then(Value::as_str), header.get("cwd").and_then(Value::as_str)) else {
        return Plan::Kept("transcript_header_unusable".into());
    };
    if m.nlink() != 1 {
        return Plan::Kept("transcript_not_single_link".into());
    }
    if has_task_artifact_owner(&bytes, &header) {
        return Plan::Kept("task_artifact_owner_native_retirement_unsupported".into());
    }
    let sha = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    Plan::Retirable { sha, dev: m.dev(), ino: m.ino(), nlink: m.nlink(), size: m.len(), mtime_ns: mtime_ns(&m), session_id: id.to_string(), cwd: cwd.to_string() }
}

enum Retired {
    Done,
    Kept(String),
    CleanupPending(String, &'static str),
}

/// 원본 `retireSessionTranscript` + `deleteSessionVerified`(식별자 재확인 → 산출물 폴더 → transcript).
fn retire_transcript(path: &str) -> Retired {
    let (sha, dev, ino, nlink, size, mt, session_id, cwd) = match plan_retirement(path) {
        Plan::Kept(r) => return Retired::Kept(r),
        Plan::Retirable { sha, dev, ino, nlink, size, mtime_ns, session_id, cwd } => (sha, dev, ino, nlink, size, mtime_ns, session_id, cwd),
    };
    let rejected = |kind: &str, msg: String| Retired::Kept(format!("verified_delete_rejected({kind}): {msg}"));
    let now = match fs::symlink_metadata(path).and_then(|m| fs::read(path).map(|b| (m, b))) {
        Ok(v) => v,
        Err(e) => return rejected("stat", io_message(&e, "lstat", path)),
    };
    let (m, bytes) = now;
    let hdr = first_line_object(&bytes);
    let same_header = hdr.as_ref().is_some_and(|h| h.get("id").and_then(Value::as_str) == Some(&session_id) && h.get("cwd").and_then(Value::as_str) == Some(&cwd));
    let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if m.file_type().is_symlink() || m.dev() != dev || m.ino() != ino || m.nlink() != nlink || m.len() != size || mtime_ns(&m) != mt || digest != sha {
        return rejected("identity", "Transcript identity does not match authorization".into());
    }
    if !same_header {
        return rejected("header", "Transcript header does not match authorization".into());
    }
    let artifacts = PathBuf::from(&path[..path.len() - ".jsonl".len()]);
    let mut artifacts_removed = false;
    match fs::symlink_metadata(&artifacts) {
        Ok(am) if am.file_type().is_symlink() || !am.is_dir() => return rejected("artifacts", "Artifacts path is not a directory".into()),
        Ok(_) => match fs::remove_dir_all(&artifacts) {
            Ok(()) => artifacts_removed = true,
            Err(e) => return Retired::CleanupPending(format!("cleanup_pending_artifacts: {}", io_message(&e, "rmdir", &artifacts.to_string_lossy())), "artifacts"),
        },
        Err(e) if is_enoent(&e) => {}
        Err(e) => return rejected("artifacts", io_message(&e, "lstat", &artifacts.to_string_lossy())),
    }
    match fs::remove_file(path) {
        Ok(()) => Retired::Done,
        Err(e) if is_enoent(&e) => Retired::Done,
        Err(e) => {
            let msg = io_message(&e, "unlink", path);
            if artifacts_removed { Retired::CleanupPending(format!("cleanup_pending_transcript: {msg}"), "transcript") } else { Retired::Kept(format!("verified_delete_rejected(error): {msg}")) }
        }
    }
}

struct Classified {
    t: Transcript,
    rec: Rec,
    size_eligible: bool,
}

/// 원본 `runGcDiskSessions`. 살아남은 transcript(블롭 표시 집합)를 돌려준다.
fn run_sessions(s: &mut Surface, transcripts: &[Transcript], refs: &References, now: f64, prune: bool) -> Vec<Transcript> {
    let max_age_ms = POLICY.sessions_max_age_days * DAY_MS;
    let mut newest: HashMap<&str, usize> = HashMap::new();
    for (i, t) in transcripts.iter().enumerate() {
        if newest.get(t.directory.as_str()).is_none_or(|j| t.mtime_ms > transcripts[*j].mtime_ms) {
            newest.insert(&t.directory, i);
        }
    }
    let mut classified: Vec<Classified> = vec![];
    for (i, t) in transcripts.iter().enumerate() {
        let mut r = new_record("sessions", &t.session_id, &t.path, t.bytes, age_days(now, t.mtime_ms));
        if t.partial {
            set(&mut r, "partial", json!(true));
        }
        let mut size_eligible = false;
        let age = super::config::js_number(POLICY.sessions_max_age_days);
        if !refs.complete {
            set(&mut r, "reason", json!(format!("reference_scan_incomplete: {}", refs.notes.join(", "))));
        } else if refs.ids.contains(&t.session_id) {
            set(&mut r, "reason", json!("referenced_by_live_surface"));
        } else if newest.get(t.directory.as_str()) == Some(&i) {
            set(&mut r, "reason", json!("most_recent_resumable_session"));
        } else if now - t.mtime_ms < max_age_ms {
            set(&mut r, "reason", json!(format!("newer_than_max_age({age}d)")));
            size_eligible = true;
        } else {
            set(&mut r, "action", json!("would_reclaim"));
            set(&mut r, "reason", json!(format!("older_than_max_age({age}d)")));
        }
        classified.push(Classified { t: t.clone(), rec: r, size_eligible });
    }
    if POLICY.sessions_max_total_bytes > 0.0 {
        let mut projected: f64 = classified.iter().filter(|c| action_of(&c.rec) != "would_reclaim").map(|c| c.t.bytes).sum();
        if projected > POLICY.sessions_max_total_bytes {
            let mut eligible: Vec<usize> = (0..classified.len()).filter(|i| classified[*i].size_eligible && action_of(&classified[*i].rec) == "keep").collect();
            eligible.sort_by(|a, b| classified[*a].t.mtime_ms.partial_cmp(&classified[*b].t.mtime_ms).unwrap());
            for i in eligible {
                if projected <= POLICY.sessions_max_total_bytes {
                    break;
                }
                set(&mut classified[i].rec, "action", json!("would_reclaim"));
                set(&mut classified[i].rec, "reason", json!(format!("over_max_total_bytes({})", super::config::js_number(POLICY.sessions_max_total_bytes))));
                projected -= classified[i].t.bytes;
            }
        }
    }
    let mut survivors = vec![];
    for c in classified.iter_mut() {
        if action_of(&c.rec) != "would_reclaim" {
            survivors.push(c.t.clone());
            continue;
        }
        if !prune {
            // 마른 실행: 폐기 선행 조건을 미리 투영한다(원본 `probeSessionRetirement`).
            if let Plan::Kept(reason) = plan_retirement(&c.t.path) {
                set(&mut c.rec, "action", json!("keep"));
                set(&mut c.rec, "reason", json!(format!("retention_declined: {reason}")));
                if reason.contains("task_artifact_owner_") {
                    set(&mut c.rec, "error", json!(reason));
                }
                survivors.push(c.t.clone());
            }
            continue;
        }
        match retire_transcript(&c.t.path) {
            Retired::Done => set(&mut c.rec, "action", json!("reclaimed")),
            Retired::CleanupPending(reason, phase) => {
                set(&mut c.rec, "action", json!("reclaim_failed"));
                set(&mut c.rec, "reason", json!(format!("retention_incomplete: {reason}")));
                set(&mut c.rec, "error", json!(reason));
                set(&mut c.rec, "phase", json!(phase));
                survivors.push(c.t.clone());
            }
            Retired::Kept(reason) => {
                set(&mut c.rec, "action", json!("keep"));
                set(&mut c.rec, "reason", json!(format!("retention_declined: {reason}")));
                if reason.contains("task_artifact_owner_") {
                    set(&mut c.rec, "error", json!(reason));
                }
                survivors.push(c.t.clone());
            }
        }
    }
    // 마른 실행의 `keep`으로 바뀐 항목도 이미 위에서 survivors에 넣었다(원래 `would_reclaim`이던 항목 중 유지된 것만).
    s.records.extend(classified.into_iter().map(|c| c.rec));
    survivors
}

#[derive(Clone, PartialEq)]
struct Mark {
    size: u64,
    mtime_ms: f64,
    ctime_ms: f64,
    dev: u64,
    ino: u64,
}

fn mark_of(m: &fs::Metadata) -> Mark {
    Mark { size: m.len(), mtime_ms: mtime_ms(m), ctime_ms: m.ctime() as f64 * 1000.0 + m.ctime_nsec() as f64 / 1_000_000.0, dev: m.dev(), ino: m.ino() }
}

fn blob_ref_re() -> &'static regex::Regex {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"blob:sha256:([0-9a-f]{64})").unwrap())
}

/// 원본 `markGcDiskTranscript`: 읽기 전후 stat이 같을 때만 표시를 기록한다.
fn mark_transcript(path: &str, referenced: &mut HashSet<String>, marked: &mut HashMap<String, Mark>, evidence: &mut Evidence, errors: &mut Errors) {
    let before = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            evidence.incomplete("transcript_unstattable_before_mark");
            push_err(errors, "blobs", path, io_message(&e, "lstat", path));
            return;
        }
    };
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            for c in blob_ref_re().captures_iter(&text) {
                referenced.insert(c[1].to_string());
            }
        }
        Err(_) => {
            evidence.incomplete("transcript_unreadable_during_mark");
            push_err(errors, "blobs", path, "transcript_unreadable_during_mark".into());
            return;
        }
    }
    let after = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            evidence.incomplete("transcript_unstattable_after_mark");
            push_err(errors, "blobs", path, io_message(&e, "lstat", path));
            return;
        }
    };
    if mark_of(&before) != mark_of(&after) {
        evidence.incomplete("sessions_changed_during_mark");
        return;
    }
    marked.insert(path.to_string(), mark_of(&after));
}

/// 원본 `findGcDiskMarkDrift`.
fn find_drift(root: &Path, accounted: &HashSet<String>, marked: &HashMap<String, Mark>, evidence: &mut Evidence, errors: &mut Errors) -> Vec<String> {
    let mut drifted = vec![];
    walk_transcripts(root, "blobs", evidence, errors, &mut |tp, _dir, m| {
        let key = tp.to_string_lossy().into_owned();
        match marked.get(&key) {
            Some(mark) => {
                if *mark != mark_of(m) {
                    drifted.push(key);
                }
            }
            None => {
                if !accounted.contains(&key) {
                    drifted.push(key);
                }
            }
        }
    });
    drifted
}

fn verify_fence(root: &Path, accounted: &HashSet<String>, marked: &HashMap<String, Mark>, evidence: &mut Evidence, errors: &mut Errors) -> bool {
    if find_drift(root, accounted, marked, evidence, errors).is_empty() {
        return true;
    }
    evidence.incomplete("sessions_changed_during_mark");
    false
}

struct Blob {
    hash: String,
    path: String,
    bytes: u64,
    mtime_ms: f64,
    mtime_ns: i128,
    dev: u64,
    ino: u64,
}

/// 원본 `listCanonicalBlobs`(`CANONICAL_BLOB_NAME`은 64자리 소문자 16진).
fn list_blobs(dir: &Path) -> Result<Vec<Blob>, std::io::Error> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if is_enoent(&e) => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut out = vec![];
    for name in names {
        if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            continue;
        }
        let p = dir.join(&name);
        let Ok(m) = fs::symlink_metadata(&p) else { continue };
        if !m.is_file() || m.nlink() != 1 {
            continue;
        }
        out.push(Blob { hash: name, path: p.to_string_lossy().into_owned(), bytes: m.len(), mtime_ms: mtime_ms(&m), mtime_ns: mtime_ns(&m), dev: m.dev(), ino: m.ino() });
    }
    Ok(out)
}

enum BlobRemoval {
    Removed,
    Refused(String),
    Failed(String),
}

/// 원본 `removeCanonicalBlob`(`exactUnlink`의 sha256 검증은 내용 해시를 다시 계산해 대신한다).
fn remove_blob(b: &Blob, before_unlink: &mut dyn FnMut() -> bool) -> BlobRemoval {
    let m = match fs::symlink_metadata(&b.path) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return BlobRemoval::Refused("blob_disappeared".into()),
        Err(e) => return BlobRemoval::Failed(format!("blob_unverifiable: {}", io_message(&e, "lstat", &b.path))),
    };
    if !m.is_file() || m.nlink() != 1 {
        return BlobRemoval::Refused("blob_not_plain_file".into());
    }
    if m.dev() != b.dev || m.ino() != b.ino || m.len() != b.bytes || mtime_ns(&m) != b.mtime_ns {
        return BlobRemoval::Refused("blob_changed".into());
    }
    if !before_unlink() {
        return BlobRemoval::Refused("blob_reference_evidence_changed".into());
    }
    match fs::read(&b.path) {
        Ok(bytes) => {
            let digest: String = Sha256::digest(&bytes).iter().map(|x| format!("{x:02x}")).collect();
            if digest != b.hash {
                return BlobRemoval::Failed("blob_unlink_failed: identity_mismatch".into());
            }
        }
        Err(e) if is_enoent(&e) => return BlobRemoval::Refused("blob_disappeared".into()),
        Err(_) => return BlobRemoval::Failed("blob_unlink_failed: io_error".into()),
    }
    match fs::remove_file(&b.path) {
        Ok(()) => BlobRemoval::Removed,
        Err(e) if is_enoent(&e) => BlobRemoval::Refused("blob_disappeared".into()),
        Err(_) => BlobRemoval::Failed("blob_unlink_failed: io_error".into()),
    }
}

fn withheld_reason(ev: &Evidence) -> String {
    format!("withheld_evidence_incomplete: {}", ev.notes.join(", "))
}

/// 원본 `runGcDiskBlobs`(표시-쓸기).
#[allow(clippy::too_many_arguments)] // 원본 runGcDiskBlobs 입력 객체의 필드 그대로.
fn run_blobs(s: &mut Surface, sessions_root: &Path, accounted: &HashSet<String>, survivors: &[Transcript], discovery: &Evidence, now: f64, prune: bool, errors: &mut Errors) {
    let mut evidence = Evidence { complete: discovery.complete, notes: discovery.notes.clone() };
    let blobs = match list_blobs(Path::new(&s.root)) {
        Ok(b) => b,
        Err(e) => {
            push_err(errors, "blobs", &s.root.clone(), io_message(&e, "scandir", &s.root));
            return;
        }
    };
    if blobs.is_empty() {
        return;
    }
    let mut referenced: HashSet<String> = HashSet::new();
    let mut marked: HashMap<String, Mark> = HashMap::new();
    let mut pending: Vec<String> = survivors.iter().map(|t| t.path.clone()).collect();
    let mut round = 0;
    loop {
        for p in &pending {
            mark_transcript(p, &mut referenced, &mut marked, &mut evidence, errors);
        }
        if !evidence.complete {
            break;
        }
        pending = find_drift(sessions_root, accounted, &marked, &mut evidence, errors);
        if pending.is_empty() || !evidence.complete {
            break;
        }
        if round == MARK_REMARK_ROUNDS {
            evidence.incomplete("sessions_changed_during_mark");
            break;
        }
        round += 1;
    }
    if evidence.complete {
        let could = blobs.iter().any(|b| !referenced.contains(&b.hash) && now - b.mtime_ms >= BLOB_GRACE_MS);
        if could {
            let quiet = verify_fence(sessions_root, accounted, &marked, &mut evidence, errors) && {
                std::thread::sleep(std::time::Duration::from_millis(MARK_QUIESCENCE_MS));
                verify_fence(sessions_root, accounted, &marked, &mut evidence, errors)
            };
            if !quiet {
                evidence.incomplete("sessions_changed_during_mark");
            }
        }
    }
    let (mut withheld, mut withheld_bytes) = (0i64, 0.0f64);
    for b in &blobs {
        let mut r = new_record("blobs", &b.hash, &b.path, b.bytes as f64, age_days(now, b.mtime_ms));
        if referenced.contains(&b.hash) {
            set(&mut r, "reason", json!("referenced_by_surviving_session"));
        } else if now - b.mtime_ms < BLOB_GRACE_MS {
            set(&mut r, "reason", json!("within_write_grace_window"));
        } else if !evidence.complete || !verify_fence(sessions_root, accounted, &marked, &mut evidence, errors) {
            set(&mut r, "reason", json!(withheld_reason(&evidence)));
            set(&mut r, "withheld", json!(true));
            withheld += 1;
            withheld_bytes += b.bytes as f64;
        } else {
            set(&mut r, "action", json!("would_reclaim"));
            set(&mut r, "reason", json!("unreferenced_by_any_surviving_session"));
        }
        if prune && action_of(&r) == "would_reclaim" {
            let removal = remove_blob(b, &mut || verify_fence(sessions_root, accounted, &marked, &mut evidence, errors));
            match removal {
                BlobRemoval::Removed => set(&mut r, "action", json!("reclaimed")),
                _ if !evidence.complete => {
                    set(&mut r, "action", json!("keep"));
                    set(&mut r, "reason", json!(withheld_reason(&evidence)));
                    set(&mut r, "withheld", json!(true));
                    withheld += 1;
                    withheld_bytes += b.bytes as f64;
                }
                BlobRemoval::Failed(reason) => {
                    set(&mut r, "action", json!("reclaim_failed"));
                    set(&mut r, "reason", json!(reason.clone()));
                    set(&mut r, "error", json!(reason));
                }
                BlobRemoval::Refused(reason) => {
                    set(&mut r, "action", json!("keep"));
                    set(&mut r, "reason", json!(reason));
                }
            }
        }
        s.records.push(r);
    }
    if !evidence.complete {
        s.declined = Some((format!("evidence_incomplete: {}", evidence.notes.join(", ")), withheld, withheld_bytes));
    }
}

enum EntryRemoval {
    Removed,
    Refused { reason: String, failed: bool, withheld: bool },
}

fn refused(reason: &str) -> EntryRemoval {
    EntryRemoval::Refused { reason: reason.into(), failed: false, withheld: false }
}

/// 원본 `removeGcDiskEntry`: 분류 뒤 바뀐 항목(inode·mtime)은 건드리지 않는다.
fn remove_entry(target: &Path, expected: &fs::Metadata) -> EntryRemoval {
    let ts = target.to_string_lossy().into_owned();
    // 원본 네이티브 삭제는 부모가 심볼릭 링크(reparse point)면 거부한다: 링크 너머의 다른 트리를 지우지 않는다.
    if let Some(parent) = target.parent()
        && fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
            return EntryRemoval::Refused { reason: "entry_remove_failed: reparse_point".into(), failed: true, withheld: false };
        }
    let cur = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return refused("entry_disappeared"),
        Err(e) => return EntryRemoval::Refused { reason: format!("entry_unverifiable: {}", io_message(&e, "lstat", &ts)), failed: true, withheld: false },
    };
    if cur.file_type().is_symlink() {
        return refused("entry_is_symlink");
    }
    if cur.ino() != expected.ino() || cur.dev() != expected.dev() {
        return refused("entry_identity_changed");
    }
    if mtime_ms(&cur) != mtime_ms(expected) {
        return refused("entry_changed");
    }
    let removed = if cur.is_dir() {
        if measure_tree(target).unreadable {
            return EntryRemoval::Refused { reason: "withheld_evidence_incomplete: tree_unreadable".into(), failed: false, withheld: true };
        }
        fs::remove_dir_all(target)
    } else {
        fs::remove_file(target)
    };
    match removed {
        Ok(()) => EntryRemoval::Removed,
        Err(e) if is_enoent(&e) => refused("entry_disappeared"),
        Err(e) => EntryRemoval::Refused { reason: format!("entry_remove_failed: {}", io_message(&e, if cur.is_dir() { "rmdir" } else { "unlink" }, &ts)), failed: true, withheld: false },
    }
}

fn apply_removal(r: &mut Rec, removal: EntryRemoval) {
    match removal {
        EntryRemoval::Removed => set(r, "action", json!("reclaimed")),
        EntryRemoval::Refused { reason, failed: true, .. } => {
            set(r, "action", json!("reclaim_failed"));
            set(r, "reason", json!(reason.clone()));
            set(r, "error", json!(reason));
        }
        EntryRemoval::Refused { reason, withheld, .. } => {
            set(r, "action", json!("keep"));
            set(r, "reason", json!(reason));
            if withheld {
                set(r, "withheld", json!(true));
            }
        }
    }
}

/// 원본 `gcDiskArtifactFamily`.
fn artifact_family(name: &str) -> String {
    let tool = regex::Regex::new(r"^\d+\.([A-Za-z0-9_-]+)\.log$").unwrap();
    if let Some(c) = tool.captures(name) {
        return format!("*.{}.log", &c[1]);
    }
    if regex::Regex::new(r"^\.artifact-id-\d+$").unwrap().is_match(name) {
        return ".artifact-id-*".into();
    }
    // Node `path.extname`: 마지막 점부터(맨 앞 점만 있는 이름은 확장자 없음).
    match name.rfind('.') {
        Some(i) if i > 0 => format!("*{}", &name[i..]),
        _ => "(no extension)".into(),
    }
}

/// 원본 `runGcDiskArtifacts`.
fn run_artifacts(s: &mut Surface, survivors: &[Transcript], refs: &References, now: f64, prune: bool, errors: &mut Errors) {
    let root = PathBuf::from(&s.root);
    let mut projects: Vec<String> = match fs::read_dir(&root) {
        Ok(rd) => rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(e) => {
            if !is_enoent(&e) {
                push_err(errors, "artifacts", &s.root.clone(), io_message(&e, "scandir", &s.root));
            }
            vec![]
        }
    };
    projects.sort();
    for project in projects {
        let directory = root.join(&project).to_string_lossy().into_owned();
        let cleanup = gc_empty::run(std::slice::from_ref(&directory), prune, true, None);
        for m in cleanup["errors"].as_array().cloned().unwrap_or_default() {
            push_err(errors, "artifacts", &directory, m.as_str().unwrap_or("").to_string());
        }
        for receipt in cleanup["records"].as_array().cloned().unwrap_or_default() {
            let reason = receipt["reason"].as_str().unwrap_or("").to_string();
            let action = receipt["action"].as_str().unwrap_or("");
            let failed = reason.starts_with("entry_remove_failed:");
            let rpath = receipt["path"].as_str().unwrap_or("");
            let age = match receipt["identity"]["mtimeNs"].as_str().and_then(|n| n.parse::<i128>().ok()) {
                Some(ns) => age_days(now, (ns / 1_000_000) as f64),
                None => json!(0),
            };
            let base = Path::new(rpath).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mut r = new_record("artifacts", &format!("{project}/{base}"), rpath, 0.0, age);
            set(&mut r, "action", json!(if action == "removed" { "reclaimed" } else if failed { "reclaim_failed" } else { "keep" }));
            set(&mut r, "reason", json!(reason));
            if action == "kept" || action == "skipped" {
                set(&mut r, "withheld", json!(true));
            }
            if failed {
                set(&mut r, "error", json!(reason));
            }
            s.records.push(r);
        }
    }
    let mut newest: HashMap<&str, usize> = HashMap::new();
    for (i, t) in survivors.iter().enumerate() {
        if newest.get(t.directory.as_str()).is_none_or(|j| t.mtime_ms > survivors[*j].mtime_ms) {
            newest.insert(&t.directory, i);
        }
    }
    let mut families: Vec<(String, i64, f64)> = vec![];
    let count = |name: &str, bytes: f64, families: &mut Vec<(String, i64, f64)>| {
        let f = artifact_family(name);
        match families.iter_mut().find(|x| x.0 == f) {
            Some(u) => {
                u.1 += 1;
                u.2 += bytes;
            }
            None => families.push((f, 1, bytes)),
        }
    };
    let (mut withheld, mut withheld_bytes) = (0i64, 0.0f64);
    for (ti, t) in survivors.iter().enumerate() {
        let dir = PathBuf::from(&t.path[..t.path.len() - ".jsonl".len()]);
        let ds = dir.to_string_lossy().into_owned();
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                if !is_enoent(&e) {
                    push_err(errors, "artifacts", &ds, io_message(&e, "scandir", &ds));
                }
                continue;
            }
        };
        let mut entries: Vec<(String, std::fs::FileType)> = rd.flatten().filter_map(|e| e.file_type().ok().map(|t| (e.file_name().to_string_lossy().into_owned(), t))).collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let retained = if !refs.complete {
            Some(format!("reference_scan_incomplete: {}", refs.notes.join(", ")))
        } else if refs.ids.contains(&t.session_id) {
            Some("referenced_by_live_surface".to_string())
        } else if newest.get(t.directory.as_str()) == Some(&ti) {
            Some("most_recent_resumable_session".to_string())
        } else {
            None
        };
        for (name, ft) in entries {
            if s.records.len() >= MAX_WALK_ENTRIES {
                push_err(errors, "artifacts", &ds, "artifact_walk_capped".into());
                break;
            }
            let target = dir.join(&name);
            let mut r = new_record("artifacts", &format!("{}/{name}", t.session_id), &target.to_string_lossy(), 0.0, json!(0));
            if ft.is_symlink() || !ft.is_file() {
                set(&mut r, "reason", json!(format!("unverified_entry: {}", if ft.is_symlink() { "symlink" } else { "not_a_regular_file" })));
                set(&mut r, "withheld", json!(true));
                s.records.push(r);
                count(&name, 0.0, &mut families);
                withheld += 1;
                continue;
            }
            let m = match fs::symlink_metadata(&target) {
                Ok(m) => m,
                Err(e) if is_enoent(&e) => continue,
                Err(e) => {
                    let msg = io_message(&e, "lstat", &target.to_string_lossy());
                    push_err(errors, "artifacts", &target.to_string_lossy(), msg.clone());
                    set(&mut r, "reason", json!(format!("entry_unverifiable: {msg}")));
                    set(&mut r, "error", json!(msg));
                    set(&mut r, "withheld", json!(true));
                    s.records.push(r);
                    count(&name, 0.0, &mut families);
                    withheld += 1;
                    continue;
                }
            };
            set(&mut r, "bytes", num(m.len() as f64));
            set(&mut r, "age_days", age_days(now, mtime_ms(&m)));
            count(&name, m.len() as f64, &mut families);
            if let Some(why) = &retained {
                set(&mut r, "reason", json!(why));
                if !refs.complete {
                    set(&mut r, "withheld", json!(true));
                    withheld += 1;
                    withheld_bytes += m.len() as f64;
                }
                s.records.push(r);
                continue;
            }
            if now - mtime_ms(&m) < BLOB_GRACE_MS {
                set(&mut r, "reason", json!("within_write_grace_window"));
                s.records.push(r);
                continue;
            }
            set(&mut r, "action", json!("would_reclaim"));
            set(&mut r, "reason", json!("unreferenced_by_any_live_session"));
            if prune {
                apply_removal(&mut r, remove_entry(&target, &m));
            }
            s.records.push(r);
        }
    }
    families.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap().then_with(|| gjc_session::locale_compare(&a.0, &b.0)));
    s.families = Some(families);
    if !refs.complete {
        s.declined = Some((format!("reference_scan_incomplete: {}", refs.notes.join(", ")), withheld, withheld_bytes));
    }
}

/// 원본 `parseGcDiskVersion`: `^v?(\d+)\.(\d+)\.(\d+)` 접두.
fn parse_version(value: &str) -> Option<[u64; 3]> {
    let c = regex::Regex::new(r"^v?(\d+)\.(\d+)\.(\d+)").unwrap().captures(value)?;
    Some([c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?])
}

fn dir_entries(dir: &Path) -> Result<Vec<(String, fs::FileType)>, std::io::Error> {
    let mut v: Vec<(String, fs::FileType)> = fs::read_dir(dir)?.flatten().filter_map(|e| e.file_type().ok().map(|t| (e.file_name().to_string_lossy().into_owned(), t))).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(v)
}

/// 원본 `runGcDiskNatives`.
fn run_natives(s: &mut Surface, now: f64, prune: bool, errors: &mut Errors) {
    let root = PathBuf::from(&s.root);
    let entries = match dir_entries(&root) {
        Ok(e) => e,
        Err(e) => {
            if !is_enoent(&e) {
                push_err(errors, "natives", &s.root.clone(), io_message(&e, "scandir", &s.root));
            }
            return;
        }
    };
    let running = parse_version(RUNNING_VERSION);
    let versioned: Vec<(String, Option<[u64; 3]>)> = entries.iter().filter(|(_, t)| t.is_dir() && !t.is_symlink()).map(|(n, _)| (n.clone(), parse_version(n))).collect();
    let mut ordered: Vec<(&String, [u64; 3])> = versioned.iter().filter_map(|(n, v)| v.map(|v| (n, v))).collect();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| gjc_session::locale_compare(b.0, a.0)));
    let mut keep: HashSet<&String> = HashSet::new();
    let mut predecessors = 0;
    for (name, version) in &ordered {
        if running.is_none_or(|r| *version >= r) {
            keep.insert(name);
            continue;
        }
        if predecessors < POLICY.natives_keep_versions {
            keep.insert(name);
            predecessors += 1;
        }
    }
    for (name, version) in &versioned {
        let dir = root.join(name);
        let ds = dir.to_string_lossy().into_owned();
        let m = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(e) => {
                push_err(errors, "natives", &ds, io_message(&e, "lstat", &ds));
                continue;
            }
        };
        let usage = measure_tree(&dir);
        let mut r = new_record("natives", name, &ds, usage.bytes, age_days(now, mtime_ms(&m)));
        if usage.partial {
            set(&mut r, "partial", json!(true));
        }
        let keep_n = POLICY.natives_keep_versions;
        if version.is_none() {
            set(&mut r, "reason", json!("unrecognized_version_directory"));
        } else if name == RUNNING_VERSION {
            set(&mut r, "reason", json!("running_version"));
        } else if keep.contains(name) {
            set(&mut r, "reason", json!(format!("retained_version(keepVersions={keep_n})")));
        } else if usage.unreadable {
            set(&mut r, "reason", json!("withheld_evidence_incomplete: tree_unreadable"));
            set(&mut r, "withheld", json!(true));
        } else {
            set(&mut r, "action", json!("would_reclaim"));
            set(&mut r, "reason", json!(format!("beyond_keep_versions({keep_n})")));
        }
        if prune && action_of(&r) == "would_reclaim" {
            apply_removal(&mut r, remove_entry(&dir, &m));
        }
        s.records.push(r);
    }
}

/// 원본 `runGcDiskBackups`.
fn run_backups(s: &mut Surface, gjc_root: &Path, now: f64, prune: bool, errors: &mut Errors) {
    let max_age_ms = POLICY.backups_max_age_days * DAY_MS;
    let mut candidates: Vec<(String, PathBuf)> = vec![];
    let root = PathBuf::from(&s.root);
    match dir_entries(&root) {
        Ok(es) => candidates.extend(es.into_iter().filter(|(_, t)| !t.is_symlink()).map(|(n, _)| (n.clone(), root.join(n)))),
        Err(e) => {
            if !is_enoent(&e) {
                push_err(errors, "backups", &s.root.clone(), io_message(&e, "scandir", &s.root));
            }
        }
    }
    match dir_entries(gjc_root) {
        Ok(es) => candidates.extend(es.into_iter().filter(|(n, t)| n.ends_with(".bak") && !t.is_symlink()).map(|(n, _)| (n.clone(), gjc_root.join(n)))),
        Err(e) => {
            if !is_enoent(&e) {
                let g = gjc_root.to_string_lossy().into_owned();
                push_err(errors, "backups", &g, io_message(&e, "scandir", &g));
            }
        }
    }
    for (id, path) in candidates {
        let ps = path.to_string_lossy().into_owned();
        let m = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                if !is_enoent(&e) {
                    push_err(errors, "backups", &ps, io_message(&e, "lstat", &ps));
                }
                continue;
            }
        };
        if m.file_type().is_symlink() {
            continue;
        }
        let usage = if m.is_dir() { measure_tree(&path) } else { Tree { bytes: m.len() as f64, partial: false, unreadable: false } };
        let mut r = new_record("backups", &id, &ps, usage.bytes, age_days(now, mtime_ms(&m)));
        if usage.partial {
            set(&mut r, "partial", json!(true));
        }
        let days = super::config::js_number(POLICY.backups_max_age_days);
        if now - mtime_ms(&m) < max_age_ms {
            set(&mut r, "reason", json!(format!("newer_than_max_age({days}d)")));
        } else if usage.unreadable {
            set(&mut r, "reason", json!("withheld_evidence_incomplete: tree_unreadable"));
            set(&mut r, "withheld", json!(true));
        } else {
            set(&mut r, "action", json!("would_reclaim"));
            set(&mut r, "reason", json!(format!("older_than_max_age({days}d)")));
        }
        if prune && action_of(&r) == "would_reclaim" {
            apply_removal(&mut r, remove_entry(&path, &m));
        }
        s.records.push(r);
    }
}

struct Summary {
    scanned: i64,
    scanned_bytes: f64,
    reclaimable: i64,
    reclaimable_bytes: f64,
    reclaimed: i64,
    reclaimed_bytes: f64,
    kept: i64,
    kept_bytes: f64,
    failed: i64,
}

fn summarize(s: &Surface) -> Summary {
    let mut m = Summary { scanned: s.records.len() as i64, scanned_bytes: 0.0, reclaimable: 0, reclaimable_bytes: 0.0, reclaimed: 0, reclaimed_bytes: 0.0, kept: 0, kept_bytes: 0.0, failed: 0 };
    for r in &s.records {
        let b = bytes_of(r);
        m.scanned_bytes += b;
        match action_of(r) {
            "would_reclaim" => {
                m.reclaimable += 1;
                m.reclaimable_bytes += b;
            }
            "reclaimed" => {
                m.reclaimed += 1;
                m.reclaimed_bytes += b;
            }
            "reclaim_failed" => {
                m.failed += 1;
                m.kept_bytes += b;
            }
            _ => {
                m.kept += 1;
                m.kept_bytes += b;
            }
        }
    }
    m
}

fn surface_json(s: &Surface, m: &Summary) -> Value {
    let mut o = Map::new();
    o.insert("surface".into(), json!(s.name));
    o.insert("root".into(), json!(s.root));
    for (k, v) in [("scanned", num(m.scanned as f64)), ("scanned_bytes", num(m.scanned_bytes)), ("reclaimable", num(m.reclaimable as f64)), ("reclaimable_bytes", num(m.reclaimable_bytes)), ("reclaimed", num(m.reclaimed as f64)), ("reclaimed_bytes", num(m.reclaimed_bytes)), ("kept", num(m.kept as f64)), ("kept_bytes", num(m.kept_bytes)), ("failed", num(m.failed as f64))] {
        o.insert(k.into(), v);
    }
    o.insert("records".into(), Value::Array(s.records.iter().cloned().map(Value::Object).collect()));
    if let Some(f) = &s.families {
        o.insert("families".into(), Value::Array(f.iter().map(|(n, c, b)| json!({"family": n, "count": c, "bytes": num(*b)})).collect()));
    }
    if let Some((reason, w, wb)) = &s.declined {
        o.insert("declined".into(), json!({"reason": reason, "withheld": w, "withheld_bytes": num(*wb)}));
    }
    Value::Object(o)
}

/// 원본 `collectGcDiskReport`.
pub fn collect_report(ctx: &Ctx, prune: bool) -> Value {
    let now = super::gc::now_ms() as f64;
    let agent_dir = ctx.paths.agent_dir().to_path_buf();
    let gjc_root = super::gc::path_resolve(&agent_dir.to_string_lossy()).parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    let sessions_root = ctx.paths.sessions_root();
    let mut errors: Errors = vec![];
    let mut sessions = Surface::new("sessions", &sessions_root);
    let mut blobs = Surface::new("blobs", &ctx.paths.blobs_dir());
    let mut artifacts = Surface::new("artifacts", &sessions_root);
    let mut natives = Surface::new("natives", &gjc_root.join("natives"));
    let mut backups = Surface::new("backups", &gjc_root.join("backups"));

    let (transcripts, evidence) = discover_transcripts(&sessions_root, &mut errors);
    let refs = collect_references(&agent_dir);
    let survivors = run_sessions(&mut sessions, &transcripts, &refs, now, prune);
    let accounted: HashSet<String> = transcripts.iter().map(|t| t.path.clone()).collect();
    run_blobs(&mut blobs, &sessions_root, &accounted, &survivors, &evidence, now, prune, &mut errors);
    run_artifacts(&mut artifacts, &survivors, &refs, now, prune, &mut errors);
    run_natives(&mut natives, now, prune, &mut errors);
    run_backups(&mut backups, &gjc_root, now, prune, &mut errors);

    let (mut scanned, mut reclaimable, mut reclaimed, mut kept, mut failed) = (0.0, 0.0, 0.0, 0.0, 0i64);
    let mut surfaces = Map::new();
    for s in [&sessions, &blobs, &artifacts, &natives, &backups] {
        let m = summarize(s);
        if s.name != "artifacts" {
            scanned += m.scanned_bytes;
            kept += m.kept_bytes;
        }
        reclaimable += m.reclaimable_bytes;
        reclaimed += m.reclaimed_bytes;
        failed += m.failed;
        surfaces.insert(s.name.into(), surface_json(s, &m));
    }
    debug_assert_eq!(surfaces.len(), SURFACES.len());
    json!({
        "dry_run": !prune,
        "policy": {"sessions_max_age_days": num(POLICY.sessions_max_age_days), "sessions_max_total_bytes": num(POLICY.sessions_max_total_bytes), "natives_keep_versions": POLICY.natives_keep_versions, "backups_max_age_days": num(POLICY.backups_max_age_days)},
        "surfaces": Value::Object(surfaces),
        "totals": {"scanned_bytes": num(scanned), "reclaimable_bytes": num(reclaimable), "reclaimed_bytes": num(reclaimed), "kept_bytes": num(kept), "failed": failed},
        "errors": errors.iter().map(|(s, sc, m)| json!({"surface": s, "scope": sc, "message": m})).collect::<Vec<_>>(),
    })
}

/// JS `Number.prototype.toFixed(1)`(정확한 이진 값 기준 반올림, 동률은 큰 쪽).
fn to_fixed1(value: f64) -> String {
    let s = format!("{value:.15}");
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let digits: Vec<u8> = frac.bytes().map(|b| b - b'0').collect();
    let mut tenths = digits.first().copied().unwrap_or(0) as u64;
    let round_up = digits.get(1).copied().unwrap_or(0) >= 5;
    let mut whole: u64 = int.parse().unwrap_or(0);
    if round_up {
        tenths += 1;
        if tenths == 10 {
            tenths = 0;
            whole += 1;
        }
    }
    format!("{whole}.{tenths}")
}

fn format_bytes(bytes: f64) -> String {
    if bytes < 1024.0 {
        return format!("{} B", super::config::js_number(bytes));
    }
    let units = ["KiB", "MiB", "GiB", "TiB"];
    let (mut value, mut unit) = (bytes / 1024.0, 0);
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{} {}", to_fixed1(value), units[unit])
}

fn heading(name: &str) -> &'static str {
    match name {
        "sessions" => "Session transcripts",
        "blobs" => "Content-addressed blobs",
        "artifacts" => "Session tool artifacts",
        "natives" => "Cached native versions",
        _ => "Update/restore backups",
    }
}

/// 원본 `buildGcDiskReportText`.
pub fn build_text(disk: &Value) -> String {
    let n = |v: &Value| v.as_f64().unwrap_or(0.0);
    let dry = disk["dry_run"] == json!(true);
    let mut lines: Vec<String> = vec![];
    lines.push(if dry { "gjc gc --disk — report only (no bytes reclaimed; pass --prune to reclaim)" } else { "gjc gc --disk --prune — reclaim" }.into());
    let p = &disk["policy"];
    lines.push(format!("  policy: sessions.maxAgeDays={} sessions.maxTotalBytes={} natives.keepVersions={} backups.maxAgeDays={}", n(&p["sessions_max_age_days"]), n(&p["sessions_max_total_bytes"]), n(&p["natives_keep_versions"]), n(&p["backups_max_age_days"])));
    lines.push(String::new());
    for name in SURFACES {
        let s = &disk["surfaces"][name];
        lines.push(format!("{} ({})", heading(name), s["root"].as_str().unwrap_or("")));
        let head = format!("  scanned={} ({}) ", n(&s["scanned"]), format_bytes(n(&s["scanned_bytes"])));
        let mid = if dry {
            format!("reclaimable={} ({}) ", n(&s["reclaimable"]), format_bytes(n(&s["reclaimable_bytes"])))
        } else {
            format!("reclaimed={} ({}) failed={} ", n(&s["reclaimed"]), format_bytes(n(&s["reclaimed_bytes"])), n(&s["failed"]))
        };
        lines.push(format!("{head}{mid}kept={} ({})", n(&s["kept"]), format_bytes(n(&s["kept_bytes"]))));
        if let Some(d) = s.get("declined") {
            let state = if n(&s["reclaimed"]) == 0.0 { "reclaimed nothing".to_string() } else { format!("reclaimed {} before withholding", n(&s["reclaimed"])) };
            lines.push(format!("  declined: {state} — {} (withheld={} ({}))", d["reason"].as_str().unwrap_or(""), n(&d["withheld"]), format_bytes(n(&d["withheld_bytes"]))));
        }
        for f in s.get("families").and_then(Value::as_array).cloned().unwrap_or_default() {
            lines.push(format!("  family {} count={} ({})", f["family"].as_str().unwrap_or(""), n(&f["count"]), format_bytes(n(&f["bytes"]))));
        }
        let mut ranked: Vec<Value> = s["records"].as_array().cloned().unwrap_or_default();
        ranked.sort_by(|a, b| {
            let ka = (a["action"] == json!("keep")) as u8;
            let kb = (b["action"] == json!("keep")) as u8;
            ka.cmp(&kb).then_with(|| n(&b["bytes"]).partial_cmp(&n(&a["bytes"])).unwrap())
        });
        for r in ranked.iter().take(MAX_RENDERED) {
            let label = match r["action"].as_str().unwrap_or("") {
                "would_reclaim" => "would reclaim".to_string(),
                "reclaimed" => "reclaimed".to_string(),
                "reclaim_failed" => match r.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                    Some(e) => format!("reclaim failed: {e}"),
                    None => "reclaim failed".to_string(),
                },
                _ => "keep".to_string(),
            };
            lines.push(format!("  [{label}] {} {}{} age={}d — {}", r["path"].as_str().unwrap_or(""), format_bytes(n(&r["bytes"])), if r.get("partial").is_some() { "+" } else { "" }, n(&r["age_days"]), r["reason"].as_str().unwrap_or("")));
        }
        if ranked.len() > MAX_RENDERED {
            lines.push(format!("  … {} more (use --json for the full list)", ranked.len() - MAX_RENDERED));
        }
        lines.push(String::new());
    }
    let errs = disk["errors"].as_array().cloned().unwrap_or_default();
    if !errs.is_empty() {
        lines.push(format!("Disk errors ({})", errs.len()));
        for e in &errs {
            lines.push(format!("  [{}/{}] {}", e["surface"].as_str().unwrap_or(""), e["scope"].as_str().unwrap_or(""), e["message"].as_str().unwrap_or("")));
        }
        lines.push(String::new());
    }
    let t = &disk["totals"];
    let tail = if dry { format!("reclaimable={}", format_bytes(n(&t["reclaimable_bytes"]))) } else { format!("reclaimed={} failed={}", format_bytes(n(&t["reclaimed_bytes"])), n(&t["failed"])) };
    lines.push(format!("Disk summary: scanned={} {tail} kept={}", format_bytes(n(&t["scanned_bytes"])), format_bytes(n(&t["kept_bytes"]))));
    lines.push(String::new());
    lines.join("\n")
}

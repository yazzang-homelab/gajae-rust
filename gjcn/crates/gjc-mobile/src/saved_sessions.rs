//! gjc가 디스크에 저장한 세션 목록(`<agentDir>/sessions/<버킷>/<시각>_<id>.jsonl`), 최신순. 원본 `bridge/src/saved-sessions.ts`.
//!
//! gjc의 ACP `session/list`는 이어 하기 목록으로 쓸 수 없어서(원본 `saved-sessions.ts:4-11`) 저장된 트랜스크립트의 머리 줄을
//! 직접 읽는다(읽기 전용. 첫 JSONL 레코드가 `{"type":"session","id","cwd","title",…}`).
//!
//! 이름 바꾸기·세션 이동은 그 줄을 다시 쓰지 않고 `{"type":"header_patch","patch":{…}}`를 덧붙인다. 가장 나중 패치가 이긴다
//! (`saved-sessions.ts:13-17`). 트랜스크립트는 자라기만 하므로 패치 훑기는 파일마다 이어서 하고, 한 쪽이 실제로 돌려주는 행이나
//! 검색어·cwd 필터가 있을 때의 모든 행에 대해서만 돈다.
//!
//! 세션 파일 찾기: `sessions/` 아래 한 단계 버킷 디렉터리(심볼릭 링크 제외) 안의 `.jsonl` 일반 파일 중 크기가 0보다 큰 것.
//! 프롬프트 없이 만든 세션이 남기는 빈 트랜스크립트는 gjc가 이어 할 수 없어 건너뛴다(`saved-sessions.ts:128-129`).
//! 디렉터리 항목은 이름 바이트 순으로 훑는다. Node의 `readdirSync`(libuv `scandir`+`alphasort`)가 정렬해 주므로, 수정 시각이 같은
//! 파일의 순서가 원본과 같아진다.
//!
//! 미구현: 없음(원본의 `SavedSessionIndex` 전부).
//!
//! 원본과 일부러 다른 점:
//! - 수정 시각은 나노초 정수로 비교·정렬하고 JS의 `mtimeMs`처럼 밀리초로 내림해 ISO 문자열을 만든다. 1970년 이전 시각은 0으로 본다.
//! - 유닉스 전용이다(`dev`/`ino`를 쓴다).
//! - 쪽 크기(`limit`)는 정수만 받는다(JS는 소수도 받아 `slice`에서 내림한다).
//! - [`SavedSessionIndex::hosted_in`]은 원본에 없다(옮겨진 세션을 돌리는 폴더 찾기, `hub`의 "원본과 다른 점").

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::state::iso_from_ms;

/// gjc가 세션 디렉터리에 두는, 그 디렉터리가 어느 폴더의 것인지 적은 파일.
const SCOPE_FILE: &str = ".gjc-managed-session-scope.v2.json";

/// 머리 줄을 찾으려고 파일 앞에서 읽는 바이트 수. `saved-sessions.ts:30`.
pub const HEADER_PROBE_BYTES: usize = 64 * 1024;
/// 패치를 훑을 때 한 번에 읽는 바이트 수. `saved-sessions.ts:31`.
pub const PATCH_SCAN_CHUNK_BYTES: usize = 1024 * 1024;
/// 한 쪽의 기본 행 수. `saved-sessions.ts:32`.
pub const PAGE_SIZE: i64 = 50;
/// 한 쪽의 최대 행 수. `saved-sessions.ts:65`의 `Math.min(…, 200)`.
pub const MAX_PAGE_SIZE: i64 = 200;
const HEADER_PATCH_MARKER: &[u8] = b"\"header_patch\"";

/// 저장된 세션 한 행. 원본 `SavedSession`(`saved-sessions.ts:19-25`).
#[derive(Debug, Clone, PartialEq)]
pub struct SavedSession {
    /// 세션 id(`sessionId`).
    pub session_id: String,
    /// 작업 디렉터리(`cwd`).
    pub cwd: String,
    /// 제목. 비어 있으면 `None`(JSON에 키가 없다).
    pub title: Option<String>,
    /// 파일 수정 시각 ISO 문자열(`updatedAt`).
    pub updated_at: String,
    /// 파일 크기(`bytes`).
    pub bytes: u64,
}

impl SavedSession {
    /// 앱으로 나가는 JSON. 키 순서는 `sessionId, cwd, title?, updatedAt, bytes`(`saved-sessions.ts:80-84`의 전개 순서).
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("sessionId".into(), Value::String(self.session_id.clone()));
        map.insert("cwd".into(), Value::String(self.cwd.clone()));
        if let Some(title) = &self.title {
            map.insert("title".into(), Value::String(title.clone()));
        }
        map.insert("updatedAt".into(), Value::String(self.updated_at.clone()));
        map.insert("bytes".into(), Value::from(self.bytes));
        Value::Object(map)
    }
}

/// 목록 한 쪽. 원본 `SavedSessionPage`(`saved-sessions.ts:27-30`).
#[derive(Debug, Clone, PartialEq)]
pub struct SavedSessionPage {
    /// 이 쪽의 행.
    pub sessions: Vec<SavedSession>,
    /// 다음 쪽이 있으면 오프셋 커서.
    pub next_cursor: Option<String>,
}

impl SavedSessionPage {
    /// 앱으로 나가는 JSON: `{sessions:[…], nextCursor?}`.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("sessions".into(), Value::Array(self.sessions.iter().map(SavedSession::to_json).collect()));
        if let Some(cursor) = &self.next_cursor {
            map.insert("nextCursor".into(), Value::String(cursor.clone()));
        }
        Value::Object(map)
    }
}

/// [`SavedSessionIndex::list`]의 인자. 원본 `list(params)`(`saved-sessions.ts:63`).
#[derive(Debug, Clone, Default)]
pub struct ListParams {
    /// 이 cwd와 같은 행만. 빈 문자열은 필터 없음(JS의 거짓 값).
    pub cwd: Option<String>,
    /// 제목·cwd·id에 들어 있어야 하는 검색어(앞뒤 공백 제거, 소문자). 비면 필터 없음.
    pub query: Option<String>,
    /// 오프셋 커서. JS `Number.parseInt(cursor, 10) || 0`처럼 읽는다.
    pub cursor: Option<String>,
    /// 쪽 크기. 기본 [`PAGE_SIZE`], 1..=[`MAX_PAGE_SIZE`]로 맞춘다.
    pub limit: Option<i64>,
}

#[derive(Debug, Clone)]
struct Header {
    session_id: String,
    cwd: String,
    title: Option<String>,
}

struct CacheEntry {
    mtime_ns: i128,
    header: Option<Header>,
}

/// 한 트랜스크립트(dev+ino로 식별)의 `[0, scanned_bytes)`에서 본 마지막 패치. `saved-sessions.ts:43-50`.
struct PatchScan {
    dev: u64,
    ino: u64,
    scanned_bytes: u64,
    title: Option<String>,
    cwd: Option<String>,
}

impl PatchScan {
    fn new(file: &FileRow) -> Self {
        Self { dev: file.dev, ino: file.ino, scanned_bytes: 0, title: None, cwd: None }
    }
}

struct FileRow {
    path: PathBuf,
    mtime_ns: i128,
    size: u64,
    dev: u64,
    ino: u64,
}

impl FileRow {
    /// JS `new Date(mtimeMs)`가 쓰는 밀리초(내림, 1970년 이전은 0).
    fn mtime_ms(&self) -> u64 {
        u64::try_from(self.mtime_ns.div_euclid(1_000_000)).unwrap_or(0)
    }
}

/// 저장된 세션 색인. 원본 `SavedSessionIndex`(`saved-sessions.ts:59-206`). 머리 줄과 패치 훑기 결과를 파일별로 캐시한다.
///
/// 메서드는 `&self`다(캐시는 `RefCell`). `await`를 건너 쓰지 않는 동기 함수다.
pub struct SavedSessionIndex {
    root: PathBuf,
    cache: RefCell<HashMap<PathBuf, CacheEntry>>,
    patches: RefCell<HashMap<PathBuf, PatchScan>>,
}

impl SavedSessionIndex {
    /// `<agent_dir>/sessions`를 루트로 하는 색인. `saved-sessions.ts:65-67`.
    pub fn new(agent_dir: &Path) -> Self {
        Self { root: agent_dir.join("sessions"), cache: RefCell::new(HashMap::new()), patches: RefCell::new(HashMap::new()) }
    }

    /// 저장된 세션을 최신순으로 한 쪽 돌려준다. `saved-sessions.ts:69-96`.
    ///
    /// 같은 세션 id가 여럿이면 가장 최근 파일만. 필터(검색어·cwd)가 있으면 모든 행에 패치를 적용해 보고 거르고, 없으면 돌려줄 행에만 적용한다.
    /// 커서가 음수면 JS `slice`처럼 뒤에서부터 센다.
    pub fn list(&self, params: &ListParams) -> SavedSessionPage {
        let limit = params.limit.unwrap_or(PAGE_SIZE).clamp(1, MAX_PAGE_SIZE);
        let offset = match params.cursor.as_deref() {
            Some(cursor) if !cursor.is_empty() => parse_int_js(cursor),
            _ => 0,
        };
        let needle = params.query.as_deref().map(|query| js_trim(query).to_lowercase()).unwrap_or_default();
        let cwd_filter = params.cwd.as_deref().unwrap_or("");
        let filtered = !needle.is_empty() || !cwd_filter.is_empty();
        let mut rows: Vec<(FileRow, Header)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for file in self.files() {
            let Some(first) = self.header(&file) else { continue };
            if seen.contains(&first.session_id) {
                continue;
            }
            let header = if filtered { self.patched(&file, first) } else { first };
            if !cwd_filter.is_empty() && header.cwd != cwd_filter {
                continue;
            }
            if !needle.is_empty() {
                let haystack = format!("{}\n{}\n{}", header.title.as_deref().unwrap_or(""), header.cwd, header.session_id).to_lowercase();
                if !haystack.contains(&needle) {
                    continue;
                }
            }
            seen.insert(header.session_id.clone());
            rows.push((file, header));
        }
        let end = offset.saturating_add(limit);
        let range = js_slice(rows.len(), offset, end);
        let sessions = rows
            .get(range)
            .unwrap_or_default()
            .iter()
            .map(|(file, header)| {
                let header = if filtered { header.clone() } else { self.patched(file, header.clone()) };
                to_saved(file, header)
            })
            .collect();
        let next_cursor = if end < i64::try_from(rows.len()).unwrap_or(i64::MAX) { Some(end.to_string()) } else { None };
        SavedSessionPage { sessions, next_cursor }
    }

    /// id로 한 세션. 패치가 적용된 행. `saved-sessions.ts:98-104`.
    pub fn find(&self, session_id: &str) -> Option<SavedSession> {
        for file in self.files() {
            let Some(header) = self.header(&file) else { continue };
            if header.session_id != session_id {
                continue;
            }
            let header = self.patched(&file, header);
            return Some(to_saved(&file, header));
        }
        None
    }

    /// 세션 `session_id`를 지금 돌리고 있는 호스트의 endpoint가 있는 폴더(그 세션을 띄운 폴더). 돌고 있지 않거나 찾지 못하면 `None`.
    ///
    /// gjc는 세션을 다른 폴더로 옮겨도(`/move`, `session.cwd.move`) endpoint 파일을 띄운 폴더에 둔다(실측, 0.20.0,
    /// `appclone/bench/host-move-acp-original.txt`). 그래서 트랜스크립트 머리의 `cwd`나 tmux 창의 현재 폴더로는 그 세션을 찾지 못한다.
    /// gjc는 세션 디렉터리마다 그 폴더의 경로를 `.gjc-managed-session-scope.v2.json`의 `canonicalPath`에 적어 두고,
    /// 세션이 옮겨 가 디렉터리가 비어도 이 파일은 남는다(실측, 같은 판). 그 폴더들을 훑어 살아 있는 endpoint를 찾는다.
    /// 세션을 한 번도 저장한 적 없는 폴더에서 띄운 세션은 찾지 못한다.
    pub fn hosted_in(&self, session_id: &str) -> Option<String> {
        let buckets = fs::read_dir(&self.root).ok()?;
        buckets.flatten().find_map(|bucket| {
            let scope: Value = serde_json::from_str(&fs::read_to_string(bucket.path().join(SCOPE_FILE)).ok()?).ok()?;
            let folder = scope.get("canonicalPath")?.as_str()?;
            let pid = crate::tmux::read_endpoint_pid(&crate::tmux::endpoint_path(folder, session_id))?;
            crate::tmux::alive(pid).then(|| folder.to_string())
        })
    }

    /// 세션의 트랜스크립트 파일 경로. `saved-sessions.ts:107-109`.
    pub fn transcript(&self, session_id: &str) -> Option<PathBuf> {
        self.files().into_iter().find(|file| self.header(file).is_some_and(|h| h.session_id == session_id)).map(|file| file.path)
    }

    /// 저장된 모든 세션 id. `saved-sessions.ts:111-117`.
    pub fn ids(&self) -> HashSet<String> {
        self.files().iter().filter_map(|file| self.header(file)).map(|header| header.session_id).collect()
    }

    /// 트랜스크립트 파일들, 수정 시각 최신순(같으면 디렉터리 이름순 → 파일 이름순). `saved-sessions.ts:119-146`.
    fn files(&self) -> Vec<FileRow> {
        let mut out = Vec::new();
        let Ok(read_root) = fs::read_dir(&self.root) else { return out };
        let mut buckets: Vec<PathBuf> = read_root
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect();
        buckets.sort_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
        for dir in buckets {
            let Ok(read_dir) = fs::read_dir(&dir) else { continue };
            let mut names: Vec<PathBuf> = read_dir
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.as_os_str().as_bytes().ends_with(b".jsonl"))
                .collect();
            names.sort_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
            for path in names {
                // 만들기만 하고 프롬프트를 보내지 않은 세션의 빈 트랜스크립트는 이어 할 수 없다(`saved-sessions.ts:137`).
                let Ok(stat) = fs::metadata(&path) else { continue };
                if stat.is_file() && stat.len() > 0 {
                    let mtime_ns = i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec());
                    out.push(FileRow { path, mtime_ns, size: stat.len(), dev: stat.dev(), ino: stat.ino() });
                }
            }
        }
        out.sort_by_key(|row| std::cmp::Reverse(row.mtime_ns));
        out
    }

    /// 머리 줄(캐시는 수정 시각이 같을 때만 쓴다). 읽거나 해석하지 못하면 `None`도 캐시한다. `saved-sessions.ts:148-172`.
    fn header(&self, file: &FileRow) -> Option<Header> {
        let cached = self.cache.borrow().get(&file.path).filter(|c| c.mtime_ns == file.mtime_ns).map(|c| c.header.clone());
        if let Some(header) = cached {
            return header;
        }
        let header = read_header(&file.path);
        self.cache.borrow_mut().insert(file.path.clone(), CacheEntry { mtime_ns: file.mtime_ns, header: header.clone() });
        header
    }

    /// 트랜스크립트의 마지막 `header_patch` 제목·cwd를 `header`에 입힌다. `saved-sessions.ts:174-179`.
    fn patched(&self, file: &FileRow, mut header: Header) -> Header {
        let (title, cwd) = self.scan_patches(file);
        if let Some(cwd) = cwd {
            header.cwd = cwd;
        }
        if let Some(title) = title {
            header.title = Some(title);
        }
        header
    }

    /// 패치를 이어서 훑는다. inode가 다르거나 파일이 줄었으면(gjc가 다시 썼다) 처음부터. `saved-sessions.ts:181-205`.
    fn scan_patches(&self, file: &FileRow) -> (Option<String>, Option<String>) {
        let mut patches = self.patches.borrow_mut();
        let scan = patches.entry(file.path.clone()).or_insert_with(|| PatchScan::new(file));
        if scan.dev != file.dev || scan.ino != file.ino || scan.scanned_bytes > file.size {
            *scan = PatchScan::new(file);
        }
        if scan.scanned_bytes < file.size {
            scan_file(scan, file);
        }
        (scan.title.clone(), scan.cwd.clone())
    }
}

fn to_saved(file: &FileRow, header: Header) -> SavedSession {
    SavedSession {
        session_id: header.session_id,
        cwd: header.cwd,
        title: header.title,
        updated_at: iso_from_ms(file.mtime_ms()),
        bytes: file.size,
    }
}

/// `offset`에서 한 번 읽는다(짧게 읽히면 이어서). 파일 끝이면 거기까지.
fn read_at_most(file: &fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    let mut done = 0usize;
    while done < buf.len() {
        let Some(rest) = buf.get_mut(done..) else { break };
        match file.read_at(rest, offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}

/// 첫 줄이 `{"type":"session","id":문자열,"cwd":문자열}`이면 머리. 아니면 `None`(원본은 예외를 삼킨다, `saved-sessions.ts:169`).
fn read_header(path: &Path) -> Option<Header> {
    let file = fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; HEADER_PROBE_BYTES];
    let read = read_at_most(&file, &mut buffer, 0).ok()?;
    let text = String::from_utf8_lossy(buffer.get(..read)?);
    let first = text.split('\n').next().unwrap_or("");
    let record: Value = serde_json::from_str(first).ok()?;
    let record = record.as_object()?;
    if record.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let session_id = record.get("id")?.as_str()?.to_string();
    let cwd = record.get("cwd")?.as_str()?.to_string();
    let title = record.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    Some(Header { session_id, cwd, title })
}

/// `scan.scanned_bytes`부터 파일 끝까지 완전한 줄만 훑는다. 아직 쓰이는 중인 마지막 줄은 다음에 다시 읽는다. 읽기 오류는 거기서 멈춘다(원본
/// `saved-sessions.ts:196-199`의 빈 `catch`).
fn scan_file(scan: &mut PatchScan, file: &FileRow) {
    let Ok(handle) = fs::File::open(&file.path) else { return };
    let mut buffer = vec![0u8; PATCH_SCAN_CHUNK_BYTES];
    let mut carry: Vec<u8> = Vec::new();
    let mut position = scan.scanned_bytes;
    while position < file.size {
        let want = usize::try_from(file.size - position).unwrap_or(usize::MAX).min(buffer.len());
        let Some(slot) = buffer.get_mut(..want) else { break };
        let read = match handle.read_at(slot, position) {
            Ok(n) => n,
            Err(_) => break,
        };
        if read == 0 {
            break;
        }
        position += read as u64;
        let mut chunk = std::mem::take(&mut carry);
        let Some(fresh) = buffer.get(..read) else { break };
        chunk.extend_from_slice(fresh);
        let Some(last_newline) = chunk.iter().rposition(|byte| *byte == b'\n') else {
            carry = chunk;
            continue;
        };
        let rest = chunk.split_off(last_newline + 1);
        chunk.truncate(last_newline);
        apply_patch_lines(scan, &chunk);
        scan.scanned_bytes = position - rest.len() as u64;
        carry = rest;
    }
}

/// `header_patch` 줄들에서 제목·cwd를 갱신한다. 깨진 줄은 gjc처럼 무시한다. `saved-sessions.ts:208-221`.
fn apply_patch_lines(scan: &mut PatchScan, lines: &[u8]) {
    if !lines.windows(HEADER_PATCH_MARKER.len()).any(|window| window == HEADER_PATCH_MARKER) {
        return;
    }
    let text = String::from_utf8_lossy(lines);
    for line in text.split('\n') {
        if !line.contains("\"header_patch\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else { continue };
        if record.get("type").and_then(Value::as_str) != Some("header_patch") {
            continue;
        }
        let Some(patch) = record.get("patch").and_then(Value::as_object) else { continue };
        if let Some(title) = patch.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            scan.title = Some(title.to_string());
        }
        if let Some(cwd) = patch.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            scan.cwd = Some(cwd.to_string());
        }
    }
}

/// JS `String.prototype.trim`에 가까운 공백 제거(BOM 포함, U+0085 제외).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// JS `Number.parseInt(text, 10) || 0`. 앞 공백·부호를 받고 숫자가 없으면 0. 넘치면 포화한다.
fn parse_int_js(text: &str) -> i64 {
    let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let (negative, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let mut value: i64 = 0;
    for c in rest.chars() {
        let Some(digit) = c.to_digit(10) else { break };
        value = value.saturating_mul(10).saturating_add(i64::from(digit));
    }
    if negative { -value } else { value }
}

/// JS `Array.prototype.slice(start, end)`의 범위. 음수는 뒤에서부터, 범위를 벗어나면 맞춘다.
fn js_slice(len: usize, start: i64, end: i64) -> std::ops::Range<usize> {
    let len_i = i64::try_from(len).unwrap_or(i64::MAX);
    let resolve = |value: i64| if value < 0 { len_i.saturating_add(value).max(0) } else { value.min(len_i) };
    let (from, to) = (resolve(start), resolve(end));
    if from >= to { 0..0 } else { (from as usize)..(to as usize) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    /// 시험용 에이전트 디렉터리(`v2-a`, `v2-b` 버킷). 끝나면 지운다.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("gjcn-saved-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("sessions/v2-a")).unwrap();
            fs::create_dir_all(dir.join("sessions/v2-b")).unwrap();
            Dir(dir)
        }
        fn file(&self, bucket: &str, id: &str) -> PathBuf {
            self.0.join("sessions").join(bucket).join(format!("2026-10-21T00-00-00-000Z_{id}.jsonl"))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set_mtime(file: &Path, sec: u64) {
        let handle = fs::OpenOptions::new().write(true).open(file).unwrap();
        handle.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(sec)).unwrap();
    }

    fn write_raw(dir: &Dir, bucket: &str, id: &str, content: &str, mtime_sec: u64) {
        let file = dir.file(bucket, id);
        fs::write(&file, content).unwrap();
        set_mtime(&file, mtime_sec);
    }

    fn write_header(dir: &Dir, bucket: &str, id: &str, header: Value, mtime_sec: u64) {
        write_raw(dir, bucket, id, &format!("{header}\n{{\"type\":\"message\"}}\n"), mtime_sec);
    }

    fn append(file: &Path, text: &str, mtime_sec: u64) {
        let mut handle = fs::OpenOptions::new().append(true).open(file).unwrap();
        handle.write_all(text.as_bytes()).unwrap();
        drop(handle);
        set_mtime(file, mtime_sec);
    }

    fn ids(page: &SavedSessionPage) -> Vec<&str> {
        page.sessions.iter().map(|s| s.session_id.as_str()).collect()
    }

    #[test]
    fn 옮겨진_세션을_돌리는_폴더를_찾는다() {
        let dir = Dir::new("hosted");
        let index = SavedSessionIndex::new(&dir.0);
        let (launched, other) = (dir.0.join("launched"), dir.0.join("other"));
        for (bucket, folder) in [("v2-a", &other), ("v2-b", &launched)] {
            fs::create_dir_all(folder.join(".gjc/state/sdk")).unwrap();
            fs::write(dir.0.join("sessions").join(bucket).join(SCOPE_FILE), json!({"schemaVersion": 1, "canonicalPath": folder.to_str().unwrap()}).to_string()).unwrap();
        }
        assert_eq!(index.hosted_in("s1"), None, "endpoint가 없다");
        let endpoint = crate::tmux::endpoint_path(launched.to_str().unwrap(), "s1");
        fs::write(&endpoint, json!({"pid": 0, "sessionId": "s1"}).to_string()).unwrap();
        assert_eq!(index.hosted_in("s1"), None, "죽은 프로세스의 endpoint는 세지 않는다");
        fs::write(&endpoint, json!({"pid": std::process::id(), "sessionId": "s1"}).to_string()).unwrap();
        assert_eq!(index.hosted_in("s1").as_deref(), launched.to_str());
        assert_eq!(index.hosted_in("s2"), None, "다른 세션");
        fs::write(dir.0.join("sessions/v2-b").join(SCOPE_FILE), "{깨짐").unwrap();
        assert_eq!(index.hosted_in("s1"), None, "읽지 못하는 표시 파일은 건너뛴다");
    }

    #[test]
    fn 버킷을_넘어_최신순이고_빈_파일_비세션_외부_파일은_건너뛴다() {
        let dir = Dir::new("newest-first");
        write_header(&dir, "v2-a", "old", json!({"type":"session","id":"old","cwd":"/w","title":"오래된 세션"}), 1_000);
        write_header(&dir, "v2-b", "new", json!({"type":"session","id":"new","cwd":"/x"}), 3_000);
        write_header(&dir, "v2-a", "mid", json!({"type":"session","id":"mid","cwd":"/w","title":""}), 2_000);
        write_raw(&dir, "v2-a", "empty", "", 4_000);
        write_raw(&dir, "v2-a", "junk", "not json\n", 5_000);
        write_header(&dir, "v2-a", "other", json!({"type":"message","id":"other","cwd":"/w"}), 6_000);
        fs::write(dir.0.join("sessions/v2-a/notes.txt"), "x").unwrap();
        let index = SavedSessionIndex::new(&dir.0);
        let page = index.list(&ListParams::default());
        assert_eq!(ids(&page), ["new", "mid", "old"]);
        assert_eq!(page.sessions[2].cwd, "/w");
        assert_eq!(page.sessions[2].title.as_deref(), Some("오래된 세션"));
        assert_eq!(page.sessions[2].updated_at, "1970-01-01T00:16:40.000Z");
        assert!(page.sessions[1].title.is_none());
        assert!(page.sessions[1].to_json().get("title").is_none());
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn 반환_json의_키_순서는_원본과_같다() {
        let dir = Dir::new("json-order");
        write_header(&dir, "v2-a", "k", json!({"type":"session","id":"k","cwd":"/w","title":"제목"}), 10);
        let index = SavedSessionIndex::new(&dir.0);
        let page = index.list(&ListParams::default());
        assert_eq!(
            page.to_json().to_string(),
            r#"{"sessions":[{"sessionId":"k","cwd":"/w","title":"제목","updatedAt":"1970-01-01T00:00:10.000Z","bytes":75}]}"#
        );
    }

    #[test]
    fn cwd와_검색어로_거르고_오프셋_커서로_쪽을_나누고_id_하나를_찾는다() {
        let dir = Dir::new("filter-page");
        for i in 0..5u64 {
            let cwd = if i % 2 == 1 { "/odd" } else { "/even" };
            write_header(&dir, "v2-a", &format!("s{i}"), json!({"type":"session","id":format!("s{i}"),"cwd":cwd,"title":format!("작업 {i}")}), 1_000 + i);
        }
        let index = SavedSessionIndex::new(&dir.0);
        let odd = index.list(&ListParams { cwd: Some("/odd".into()), ..Default::default() });
        assert_eq!(ids(&odd), ["s3", "s1"]);
        let query = index.list(&ListParams { query: Some("작업 2".into()), ..Default::default() });
        assert_eq!(ids(&query), ["s2"]);
        let first = index.list(&ListParams { limit: Some(2), ..Default::default() });
        assert_eq!(ids(&first), ["s4", "s3"]);
        assert_eq!(first.next_cursor.as_deref(), Some("2"));
        let last = index.list(&ListParams { limit: Some(2), cursor: Some("4".into()), ..Default::default() });
        assert_eq!(ids(&last), ["s0"]);
        assert!(last.next_cursor.is_none());
        assert_eq!(index.find("s1").map(|s| s.cwd), Some("/odd".to_string()));
        assert!(index.find("missing").is_none());
    }

    #[test]
    fn 쪽_크기는_1에서_200으로_맞추고_이상한_커서는_0으로_읽는다() {
        let dir = Dir::new("limit-cursor");
        for i in 0..3u64 {
            write_header(&dir, "v2-a", &format!("s{i}"), json!({"type":"session","id":format!("s{i}"),"cwd":"/w"}), 100 + i);
        }
        let index = SavedSessionIndex::new(&dir.0);
        let zero = index.list(&ListParams { limit: Some(0), ..Default::default() });
        assert_eq!(ids(&zero), ["s2"]);
        assert_eq!(zero.next_cursor.as_deref(), Some("1"));
        let junk = index.list(&ListParams { cursor: Some("abc".into()), limit: Some(1), ..Default::default() });
        assert_eq!(ids(&junk), ["s2"]);
        let spaced = index.list(&ListParams { cursor: Some(" 1x".into()), limit: Some(1), ..Default::default() });
        assert_eq!(ids(&spaced), ["s1"]);
        // 음수 커서는 JS slice처럼 뒤에서부터 센다: slice(-1, 0) → 빈 쪽.
        let negative = index.list(&ListParams { cursor: Some("-1".into()), limit: Some(1), ..Default::default() });
        assert!(negative.sessions.is_empty());
        let huge = index.list(&ListParams { limit: Some(10_000), ..Default::default() });
        assert_eq!(huge.sessions.len(), 3);
        assert!(huge.next_cursor.is_none());
    }

    #[test]
    fn 같은_세션_id_파일이_여럿이면_가장_최근_것만_나온다() {
        let dir = Dir::new("dedupe");
        write_header(&dir, "v2-a", "dup", json!({"type":"session","id":"same","cwd":"/old"}), 1_000);
        write_header(&dir, "v2-b", "dup", json!({"type":"session","id":"same","cwd":"/new"}), 2_000);
        let index = SavedSessionIndex::new(&dir.0);
        let page = index.list(&ListParams::default());
        assert_eq!(ids(&page), ["same"]);
        assert_eq!(page.sessions[0].cwd, "/new");
        assert_eq!(index.transcript("same"), Some(dir.file("v2-b", "dup")));
        assert_eq!(index.ids(), HashSet::from(["same".to_string()]));
    }

    #[test]
    fn 머리_줄을_다시_쓰면_수정_시각이_바뀔_때_새_제목을_읽는다() {
        let dir = Dir::new("rewrite-header");
        write_header(&dir, "v2-a", "t", json!({"type":"session","id":"t","cwd":"/w","title":"처음"}), 1_000);
        let index = SavedSessionIndex::new(&dir.0);
        assert_eq!(index.list(&ListParams::default()).sessions[0].title.as_deref(), Some("처음"));
        write_header(&dir, "v2-a", "t", json!({"type":"session","id":"t","cwd":"/w","title":"바뀜"}), 2_000);
        assert_eq!(index.list(&ListParams::default()).sessions[0].title.as_deref(), Some("바뀜"));
    }

    #[test]
    fn header_patch로_바꾼_이름과_이동이_머리_줄을_이기고_나중_것이_이긴다() {
        let dir = Dir::new("header-patch");
        write_header(&dir, "v2-a", "r", json!({"type":"session","id":"r","cwd":"/w","title":"자동 제목"}), 1_000);
        write_header(&dir, "v2-a", "q", json!({"type":"session","id":"q","cwd":"/w"}), 500);
        let file = dir.file("v2-a", "r");
        let index = SavedSessionIndex::new(&dir.0);
        assert_eq!(index.list(&ListParams::default()).sessions[0].title.as_deref(), Some("자동 제목"));

        let patch = json!({"type":"header_patch","patch":{"title":"폰에서 바꾼 이름","titleSource":"user"}});
        append(&file, &format!("{patch}\n{{\"type\":\"message\"}}\n"), 2_000);
        assert_eq!(index.list(&ListParams::default()).sessions[0].title.as_deref(), Some("폰에서 바꾼 이름"));
        assert_eq!(index.find("r").and_then(|s| s.title).as_deref(), Some("폰에서 바꾼 이름"));
        let by_query = index.list(&ListParams { query: Some("폰에서".into()), ..Default::default() });
        assert_eq!(ids(&by_query), ["r"]);

        // 이어 훑기: 덧붙은 바이트만 읽고, 쓰는 중인 반쪽 줄은 나중에 다시 읽는다.
        let half = json!({"type":"header_patch","patch":{"title":"두 번째","cwd":"/moved"}}).to_string();
        let (head, tail) = half.split_at(20);
        append(&file, head, 3_000);
        assert_eq!(index.list(&ListParams::default()).sessions[0].title.as_deref(), Some("폰에서 바꾼 이름"));
        append(&file, &format!("{tail}\n{}\n", json!({"type":"header_patch","patch":{"starred":true}})), 4_000);
        let page = index.list(&ListParams::default());
        assert_eq!(page.sessions[0].title.as_deref(), Some("두 번째"));
        assert_eq!(page.sessions[0].cwd, "/moved");
        assert_eq!(ids(&index.list(&ListParams { cwd: Some("/moved".into()), ..Default::default() })), ["r"]);
        assert_eq!(ids(&index.list(&ListParams { cwd: Some("/w".into()), ..Default::default() })), ["q"]);

        // 새 inode로 다시 쓰면 패치 없는 새 내용이 이긴다.
        let tmp = dir.0.join("rewrite.tmp");
        fs::write(&tmp, format!("{}\n", json!({"type":"session","id":"r","cwd":"/w","title":"재작성"}))).unwrap();
        fs::rename(&tmp, &file).unwrap();
        set_mtime(&file, 5_000);
        let page = index.list(&ListParams::default());
        assert_eq!(page.sessions[0].title.as_deref(), Some("재작성"));
        assert_eq!(page.sessions[0].cwd, "/w");
    }

    #[test]
    fn header_patch가_여러_번이면_필드별로_마지막_비어_있지_않은_값이_이긴다() {
        let dir = Dir::new("many-patches");
        let header = json!({"type":"session","id":"m","cwd":"/w","title":"처음"});
        let lines = [
            header.to_string(),
            json!({"type":"header_patch","patch":{"title":"A","cwd":"/a"}}).to_string(),
            "{\"type\":\"header_patch\",깨진 줄".to_string(),
            json!({"type":"header_patch","patch":{"title":""}}).to_string(),
            json!({"type":"header_patch","patch":"문자열"}).to_string(),
            json!({"type":"header_patch","patch":null}).to_string(),
            json!({"type":"message","text":"\"header_patch\""}).to_string(),
            json!({"type":"header_patch","patch":{"title":"B"}}).to_string(),
        ];
        write_raw(&dir, "v2-a", "m", &format!("{}\n", lines.join("\n")), 100);
        let index = SavedSessionIndex::new(&dir.0);
        let found = index.find("m").unwrap();
        assert_eq!(found.title.as_deref(), Some("B"));
        assert_eq!(found.cwd, "/a");
    }

    #[test]
    fn 머리_줄이_없거나_깨진_파일은_어디에도_나오지_않는다() {
        let dir = Dir::new("bad-heads");
        write_raw(&dir, "v2-a", "nohead", &format!("{}\n", json!({"type":"message"})), 10);
        write_raw(&dir, "v2-a", "noid", &format!("{}\n", json!({"type":"session","cwd":"/w"})), 20);
        write_raw(&dir, "v2-a", "nocwd", &format!("{}\n", json!({"type":"session","id":"x"})), 30);
        write_raw(&dir, "v2-a", "num", &format!("{}\n", json!({"type":"session","id":1,"cwd":"/w"})), 40);
        write_raw(&dir, "v2-a", "arr", "[1,2]\n", 50);
        write_raw(&dir, "v2-a", "broken", "{\"type\":\"session\",\"id\":\"b\"", 60);
        write_header(&dir, "v2-a", "ok", json!({"type":"session","id":"ok","cwd":"/w"}), 5);
        let index = SavedSessionIndex::new(&dir.0);
        assert_eq!(ids(&index.list(&ListParams::default())), ["ok"]);
        assert_eq!(index.ids(), HashSet::from(["ok".to_string()]));
        assert!(index.transcript("x").is_none());
    }

    #[test]
    fn 머리_줄에_개행이_없는_한_줄_파일도_머리로_읽는다() {
        let dir = Dir::new("no-newline");
        write_raw(&dir, "v2-a", "one", &json!({"type":"session","id":"one","cwd":"/w"}).to_string(), 10);
        let index = SavedSessionIndex::new(&dir.0);
        assert_eq!(ids(&index.list(&ListParams::default())), ["one"]);
    }

    #[test]
    fn 심볼릭_링크_버킷과_jsonl이_아닌_이름은_훑지_않는다() {
        let dir = Dir::new("symlink-bucket");
        let outside = dir.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("x.jsonl"), format!("{}\n", json!({"type":"session","id":"linked","cwd":"/w"}))).unwrap();
        std::os::unix::fs::symlink(&outside, dir.0.join("sessions/link")).unwrap();
        fs::write(dir.0.join("sessions/loose.jsonl"), format!("{}\n", json!({"type":"session","id":"loose","cwd":"/w"}))).unwrap();
        write_raw(&dir, "v2-a", "ok", &format!("{}\n", json!({"type":"session","id":"ok","cwd":"/w"})), 10);
        let index = SavedSessionIndex::new(&dir.0);
        assert_eq!(ids(&index.list(&ListParams::default())), ["ok"]);
    }

    #[test]
    fn 검색어는_앞뒤_공백을_없애고_대소문자를_가리지_않으며_제목_cwd_id를_본다() {
        let dir = Dir::new("query");
        write_header(&dir, "v2-a", "a", json!({"type":"session","id":"abc-123","cwd":"/Work/Proj","title":"Hello"}), 10);
        write_header(&dir, "v2-a", "b", json!({"type":"session","id":"zzz","cwd":"/other"}), 20);
        let index = SavedSessionIndex::new(&dir.0);
        let query = |q: &str| index.list(&ListParams { query: Some(q.into()), ..Default::default() });
        assert_eq!(ids(&query("  HELLO ")), ["abc-123"]);
        assert_eq!(ids(&query("work/proj")), ["abc-123"]);
        assert_eq!(ids(&query("ABC-1")), ["abc-123"]);
        assert!(query("없는말").sessions.is_empty());
        assert_eq!(ids(&query("   ")), ["zzz", "abc-123"]);
    }

    #[test]
    fn 세션_디렉터리가_없으면_빈_목록이다() {
        let index = SavedSessionIndex::new(Path::new("/nonexistent/gjc"));
        let page = index.list(&ListParams::default());
        assert_eq!(page.to_json(), json!({"sessions": []}));
        assert!(index.ids().is_empty());
    }

    #[test]
    fn js_도우미의_경계값() {
        assert_eq!(parse_int_js("12abc"), 12);
        assert_eq!(parse_int_js("+7"), 7);
        assert_eq!(parse_int_js("-3"), -3);
        assert_eq!(parse_int_js("-"), 0);
        assert_eq!(parse_int_js("99999999999999999999999"), i64::MAX);
        assert_eq!(js_slice(5, -2, 10), 3..5);
        assert_eq!(js_slice(5, 3, 2), 0..0);
        assert_eq!(js_slice(5, 9, 12), 0..0);
        assert_eq!(js_slice(3, -10, 2), 0..2);
    }
}

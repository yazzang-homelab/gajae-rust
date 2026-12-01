//! tmux 소유자 수명주기 저장소의 바닥 계층. 원본 `gjc-runtime/tmux-owner-isolation.ts`(`lifecyclePaths`·`readJson`·`atomicWrite`·SQLite 잠금)와
//! `owner-lifecycle-path.ts`, 네이티브 `verifyOwnerOnlyPathSecurity`·`readOwnerOnlyFile`(`pi-natives/src/path_identity.rs`).
//!
//! 원본 잠금은 `owner-locks.sqlite`(0바이트 빈 파일)에 `BEGIN IMMEDIATE`로 SQLite 쓰기 잠금을 잡는 것이다. 이 파일은 데이터를 쓰지 않으므로
//! 실제 잠금은 SQLite가 POSIX `fcntl` 바이트 범위(PENDING/RESERVED/SHARED)에 거는 것이 전부다. 같은 바이트 범위를 직접 걸어(`Lock`) 원본(Bun SQLite)
//! 프로세스와 서로 배제한다(SQLite 라이브러리를 새로 들이지 않는다).

use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

/// 원본 `LifecyclePaths`(Linux에서 쓰는 것만).
#[derive(Clone, Debug)]
pub struct Paths {
    pub root: String,
    pub generation_file: String,
    pub generation_marker_file: String,
    pub intent_file: String,
    pub verdict_file: String,
    pub verdict_alias_file: String,
    pub incident_file: String,
    pub lock_database_file: String,
    pub journal_file: String,
    pub supervisor_index_file: String,
    pub relay_file: String,
    pub relay_pending_file: String,
}

pub use gjc_sdk_state::js::encode_uri_component;

pub fn lifecycle_paths(state_dir: &str, session_id: &str, generation: &str) -> Paths {
    let root = format!("{}/{}/owner-lifecycle", state_dir.trim_end_matches('/'), session_id);
    let join = |name: String| format!("{root}/{name}");
    Paths {
        generation_file: join("generation.json".into()),
        generation_marker_file: join(format!("generation-{}.published.json", encode_uri_component(generation))),
        intent_file: join(format!("intent-{generation}.json")),
        verdict_file: join(format!("verdict-{generation}.json")),
        verdict_alias_file: join("verdict.json".into()),
        incident_file: join(format!("incident-{generation}.json")),
        lock_database_file: join("owner-locks.sqlite".into()),
        journal_file: join(format!("verdict-{generation}.journal")),
        supervisor_index_file: join(format!("supervisor-{generation}.json")),
        relay_file: join(format!("relay-{generation}.json")),
        relay_pending_file: join(format!("relay-{generation}.pending.json")),
        root,
    }
}

/// 현재 시각을 JS `toISOString()` 모양으로.
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn iso_from_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)).unwrap_or_default()
}

/// JS `Date.parse`(ISO 모양만): 해석 실패는 `None`(NaN).
pub fn parse_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value).ok().map(|d| d.timestamp_millis())
}

/// 원본 `isCanonicalUtcTimestamp`.
pub fn is_canonical_utc(value: &str) -> bool {
    let re = regex::Regex::new(r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{3}))?Z$").unwrap();
    let Some(c) = re.captures(value) else { return false };
    let n = |i: usize| c[i].parse::<u32>().unwrap();
    let (year, month, day, hour, minute, second) = (n(1), n(2), n(3), n(4), n(5), n(6));
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return false;
    }
    let days = if month == 2 {
        if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) { 29 } else { 28 }
    } else if [4, 6, 9, 11].contains(&month) {
        30
    } else {
        31
    };
    day >= 1 && day <= days
}

/// 원본 `assertNoLinkedComponent`: 존재하는 모든 구성요소가 진짜 디렉터리여야 한다(없는 첫 구성요소에서 멈춘다).
pub fn assert_no_linked_component(target: &str) -> Result<(), String> {
    let mut current = std::path::PathBuf::from("/");
    for component in Path::new(target).components() {
        use std::path::Component;
        match component {
            Component::Normal(name) => current.push(name),
            _ => continue,
        }
        match fs::symlink_metadata(&current) {
            Ok(m) => {
                if !m.is_dir() {
                    return Err("owner_lifecycle_root_unsafe".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// 원본 `ensureOwnerLifecycleDirectorySync`: 링크가 끼어 있으면 아무것도 만들기 전에 `false`. 없는 폴더는 0700으로 만든다.
pub fn ensure_dir(root: &str) -> bool {
    let target = resolve_path(root);
    if assert_no_linked_component(&target).is_err() {
        return false;
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&target).is_ok()
}

/// `path.resolve`: 상대 경로는 cwd 기준으로 잇고 `.`·`..`·중복 `/`를 정리한다.
pub fn resolve_path(p: &str) -> String {
    let joined = if p.starts_with('/') { p.to_string() } else { format!("{}/{p}", std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()) };
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// 원본 `isPlainOwnerLifecycleFile`: 링크 하나짜리 일반 파일.
pub fn is_plain_file(file: &str) -> bool {
    fs::symlink_metadata(file).map(|m| m.is_file() && m.nlink() == 1).unwrap_or(false)
}

/// 네이티브 `verifyOwnerOnlyPathSecurity`(Linux): 경로 어디에도 심볼릭 링크가 없고, 소유자가 현재 유효 uid이며, 모드가 정확히
/// 디렉터리 0700·파일 0600이고, 접근/기본 ACL 확장 속성이 없다. 돌려주는 값은 실패 코드(성공이면 `Ok`).
pub fn verify_owner_only(path: &str, kind: &str) -> Result<(), &'static str> {
    let target = resolve_path(path);
    let mut current = std::path::PathBuf::from("/");
    let comps: Vec<_> = Path::new(&target).components().filter_map(|c| if let std::path::Component::Normal(n) = c { Some(n.to_owned()) } else { None }).collect();
    for (i, name) in comps.iter().enumerate() {
        current.push(name);
        let m = fs::symlink_metadata(&current).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "not_found" } else { "io_error" })?;
        let last = i + 1 == comps.len();
        if m.file_type().is_symlink() {
            return Err("identity_mismatch");
        }
        if !last && !m.is_dir() {
            return Err("not_directory");
        }
        if last {
            let want_dir = kind == "directory";
            if want_dir != m.is_dir() || (!want_dir && !m.is_file()) {
                return Err("not_directory");
            }
            // SAFETY: geteuid는 전제가 없다.
            if m.uid() != unsafe { libc::geteuid() } {
                return Err("owner_mismatch");
            }
            if m.mode() & 0o777 != if want_dir { 0o700 } else { 0o600 } {
                return Err("mode_mismatch");
            }
            if has_acl(&current, "system.posix_acl_access") || (want_dir && has_acl(&current, "system.posix_acl_default")) {
                return Err("acl_present");
            }
        }
    }
    if comps.is_empty() {
        return Err("not_directory");
    }
    Ok(())
}

fn has_acl(path: &Path, name: &str) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let (Ok(p), Ok(n)) = (std::ffi::CString::new(path.as_os_str().as_bytes()), std::ffi::CString::new(name)) else { return true };
    // SAFETY: 두 문자열은 NUL 종료이고 크기 0 호출은 길이만 묻는다.
    let r = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), std::ptr::null_mut(), 0) };
    if r >= 0 {
        return true;
    }
    !matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA) | Some(libc::ENOTSUP))
}

/// 네이티브 `readOwnerOnlyFile` + `readSecureOwnerJson`: 0600 소유자 파일을 한 줄 JSON(끝 `\n` 하나)으로 읽는다.
#[allow(dead_code)] // 원본 readSecureOwnerJson의 admission·supervisor·tmux-owner-isolation 읽기 경로 미연결(보고 참조)
pub fn read_secure_owner_json(file: &str) -> Result<Value, String> {
    let unavailable = || "owner_evidence_unavailable".to_string();
    verify_owner_only(file, "file").map_err(|_| unavailable())?;
    let mut f = File::open(file).map_err(|_| unavailable())?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).map_err(|_| unavailable())?;
    if bytes.is_empty() || bytes.len() > 65536 {
        return Err(unavailable());
    }
    verify_owner_only(file, "file").map_err(|_| unavailable())?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !text.ends_with('\n') || text.find('\n') != Some(text.len() - 1) || text.contains('\r') {
        return Err("owner_evidence_framing_invalid".into());
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// 원본 `readJson`: 파싱되는 객체만, 아니면 `None`.
pub fn read_json(file: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
    if v.is_object() { Some(v) } else { None }
}

pub fn fsync_dir(dir: &str) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

/// 원본 `atomicWrite`: 임시 파일(`wx` 0600)에 쓰고 fsync, rename, 폴더 fsync.
pub fn atomic_write(file: &str, data: &Value) -> std::io::Result<()> {
    let temp = format!("{file}.{}.tmp", uuid::Uuid::new_v4());
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    f.write_all(format!("{}\n", serde_json::to_string(data).unwrap_or_default()).as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&temp, file)?;
    fsync_dir(Path::new(file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into()).as_str())
}

/// `wx` 0600으로 새로 만들고 한 줄 JSON을 쓴다. 이미 있으면 `AlreadyExists`.
pub fn create_new_json(file: &str, data: &Value, sync: bool) -> std::io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    f.write_all(format!("{}\n", serde_json::to_string(data).unwrap_or_default()).as_bytes())?;
    if sync {
        f.sync_all()?;
    }
    Ok(())
}

// ───────────────────────── SQLite 호환 잠금 ─────────────────────────

const PENDING_BYTE: i64 = 0x4000_0000;
const RESERVED_BYTE: i64 = PENDING_BYTE + 1;
const SHARED_FIRST: i64 = PENDING_BYTE + 2;
const SHARED_SIZE: i64 = 510;

fn fcntl_range(fd: i32, kind: i16, start: i64, len: i64) -> bool {
    // SAFETY: flock 구조체는 0으로 채운 뒤 필요한 칸만 채우고 F_SETLK에 넘긴다.
    unsafe {
        let mut fl: libc::flock = std::mem::zeroed();
        fl.l_type = kind;
        fl.l_whence = libc::SEEK_SET as i16;
        fl.l_start = start;
        fl.l_len = len;
        libc::fcntl(fd, libc::F_SETLK, &fl) == 0
    }
}

/// SQLite `BEGIN IMMEDIATE`가 거는 잠금(SHARED 뒤 RESERVED)을 한 번 시도한다.
fn try_begin_immediate(fd: i32) -> bool {
    if !fcntl_range(fd, libc::F_RDLCK as i16, PENDING_BYTE, 1) {
        return false;
    }
    let shared = fcntl_range(fd, libc::F_RDLCK as i16, SHARED_FIRST, SHARED_SIZE);
    fcntl_range(fd, libc::F_UNLCK as i16, PENDING_BYTE, 1);
    if !shared {
        return false;
    }
    if !fcntl_range(fd, libc::F_WRLCK as i16, RESERVED_BYTE, 1) {
        fcntl_range(fd, libc::F_UNLCK as i16, SHARED_FIRST, SHARED_SIZE);
        return false;
    }
    true
}

/// 원본 `acquireSqliteLockSync`가 돌려주는 열린 DB. 버리면(닫으면) 잠금이 풀린다(`COMMIT` 후 `close`와 같다).
pub struct Lock {
    _file: File,
}

/// 원본 `acquireSqliteLockSync(paths, waitMs, existingOnly)`.
pub fn acquire_lock(paths: &Paths, wait_ms: u64, existing_only: bool) -> Option<Lock> {
    if existing_only {
        if verify_owner_only(&paths.root, "directory").is_err() || verify_owner_only(&paths.lock_database_file, "file").is_err() {
            return None;
        }
    } else if !ensure_dir(&paths.root) {
        return None;
    } else {
        // 원본 `openOwnerLockDatabase(create=true)`: 없으면 `wx` 0600으로 만들어 바로 닫는다.
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&paths.lock_database_file) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    if !is_plain_file(&paths.lock_database_file) {
        return None;
    }
    let file = OpenOptions::new().read(true).write(true).open(&paths.lock_database_file).ok()?;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        if try_begin_immediate(file.as_raw_fd()) {
            return Some(Lock { _file: file });
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

//! `gjc doctor` 공통 부품. 원본 `cli/doctor/ids.ts`(논리 ID·루트 해석)·`files.ts`(한 파일 안전 읽기)·`context.ts`(진단 문맥)·`checks.ts`의 `doctorCheck`.
//!
//! 점검 결과는 `serde_json::Value`(키 순서 보존)로 만든다: 원본 `doctorCheck`가 `{id, targetId, dependsOn, remediationIds, evidence, observedAt, ...result}`로
//! 펼치기 때문에 결과가 덮어쓰는 키는 제자리에 남고 새 키는 뒤에 붙는다(JSON 출력 순서가 그대로 보인다).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// 원본 `canonicalDigest`.
pub fn canonical_digest(parts: &[&str]) -> String {
    let mut all = vec![Value::String("gjc-doctor-logical-id-v1".to_string())];
    all.extend(parts.iter().map(|p| Value::String((*p).to_string())));
    let text = serde_json::to_string(&Value::Array(all)).unwrap_or_default();
    hex(&Sha256::digest(text.as_bytes()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `ResolvedRoot`.
#[derive(Clone, Debug)]
pub struct Root {
    pub locator: String,
    pub root_id: String,
    pub resolved: bool,
}

/// 원본 `resolveDoctorRoot`: 없는 꼬리를 떼고 존재하는 조상을 `realpath`로 풀어 다시 붙인다. 판정 불가면 절대 경로 그대로.
pub fn resolve_root(kind: &str, locator: &Path) -> Root {
    let absolute = std::path::absolute(locator).unwrap_or_else(|_| locator.to_path_buf());
    let absolute = lexical_normalize(&absolute);
    let mut current = absolute.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut resolved = true;
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    resolved = false;
                    break;
                };
                if let Some(name) = current.file_name() {
                    missing.insert(0, name.to_os_string());
                }
                current = parent;
            }
            Err(_) => {
                resolved = false;
                break;
            }
        }
    }
    let normalized = if resolved {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut p = real;
                for m in &missing {
                    p.push(m);
                }
                p.to_string_lossy().into_owned()
            }
            Err(_) => {
                resolved = false;
                absolute.to_string_lossy().into_owned()
            }
        }
    } else {
        absolute.to_string_lossy().into_owned()
    };
    let root_id = format!("r{}", canonical_digest(&[kind, &normalized]));
    Root { locator: normalized, root_id, resolved }
}

/// `path.resolve`처럼 `.`·`..`을 어휘적으로 접는다.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn digest64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 원본 `isDoctorTargetId`.
pub fn is_target_id(value: &str) -> bool {
    let parts: Vec<&str> = value.split(':').collect();
    let root = |s: &str| s.len() == 65 && s.starts_with('r') && digest64(&s[1..]);
    let scoped = |s: &str| matches!(s, "user" | "project");
    let named = |s: &str| s.len() == 65 && s.starts_with('n') && digest64(&s[1..]);
    let pathed = |s: &str| s.len() == 65 && s.starts_with('p') && digest64(&s[1..]);
    if parts.len() < 3 || parts[0] != "t1" || !root(parts[2]) {
        return false;
    }
    match (parts[1], parts.len()) {
        ("config", 5) => scoped(parts[3]) && matches!(parts[4], "skills.enabled" | "skills.enableSkillCommands"),
        ("mcp", 6) => scoped(parts[3]) && named(parts[4]) && matches!(parts[5], "autoload" | "enabled"),
        ("permission", 5) => parts[3] == "user" && parts[4] == "config-yml",
        ("binary", 5) => parts[3] == "standalone" && pathed(parts[4]),
        ("link", 4) => pathed(parts[3]),
        ("plugin", 6) => matches!(parts[3], "gjc" | "npm" | "marketplace") && scoped(parts[4]) && named(parts[5]),
        ("service", 4) => matches!(parts[3], "broker" | "telegram" | "discord" | "slack"),
        ("artifact", 5) => matches!(parts[3], "broker" | "telegram" | "discord" | "slack") && matches!(parts[4], "discovery" | "owner-lock" | "startup-marker"),
        _ => false,
    }
}

/// 원본 `DoctorFileObservation`(공개 보고서에 쓰이는 부분만).
#[derive(Clone, Debug)]
pub enum Observation {
    Read { text: String, mode: u32, owner: u32 },
    Failed { status: &'static str, errno: Option<&'static str> },
}

impl Observation {
    pub fn status(&self) -> &'static str {
        match self {
            Observation::Read { .. } => "read",
            Observation::Failed { status, .. } => status,
        }
    }
    pub fn errno(&self) -> Option<&'static str> {
        match self {
            Observation::Failed { errno, .. } => *errno,
            _ => None,
        }
    }
}

pub const DOCTOR_FILE_LIMIT: u64 = 1024 * 1024;

/// 원본 `doctorErrno`: 알려진 오류 이름만 노출한다.
fn errno_of(e: &std::io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(2) => "ENOENT",
        Some(13) => "EACCES",
        Some(1) => "EPERM",
        Some(21) => "EISDIR",
        Some(20) => "ENOTDIR",
        Some(40) => "ELOOP",
        Some(24) => "EMFILE",
        Some(23) => "ENFILE",
        Some(5) => "EIO",
        Some(116) => "ESTALE",
        Some(22) => "EINVAL",
        Some(28) => "ENOSPC",
        Some(30) => "EROFS",
        Some(16) => "EBUSY",
        _ => "unknown_io_error",
    }
}

fn failed(e: &std::io::Error) -> Observation {
    let errno = errno_of(e);
    Observation::Failed { status: if errno == "ENOENT" { "missing" } else { "unreadable" }, errno: Some(errno) }
}

type Identity = (u64, u64, u64, i64, i64, u32, u32, u64);

fn identity(m: &std::fs::Metadata) -> Identity {
    (m.dev(), m.ino(), m.size(), m.mtime_nsec() + m.mtime() * 1_000_000_000, m.ctime_nsec() + m.ctime() * 1_000_000_000, m.mode(), m.uid(), m.nlink())
}

/// 원본 `readDoctorFile`: 상한 있는 일반 파일 하나. 심볼릭 링크·비일반·상한 초과·읽는 동안 바뀜은 각자의 상태로, 접근 실패를 없음으로 추정하지 않는다.
pub fn read_file(path: &Path, limit: u64) -> Observation {
    let before = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => return failed(&e),
    };
    if before.file_type().is_symlink() {
        return Observation::Failed { status: "symlink", errno: None };
    }
    if !before.is_file() {
        return Observation::Failed { status: "not_regular", errno: None };
    }
    if before.len() > limit {
        return Observation::Failed { status: "limit_exceeded", errno: None };
    }
    let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) => return failed(&e),
    };
    let opened = match file.metadata() {
        Ok(m) => m,
        Err(e) => return failed(&e),
    };
    let parent = path.parent().unwrap_or(Path::new("."));
    match std::fs::symlink_metadata(parent) {
        Ok(p) if p.file_type().is_symlink() || !p.is_dir() => return Observation::Failed { status: "symlink", errno: None },
        Ok(_) => {}
        Err(e) => return failed(&e),
    }
    if !opened.is_file() || identity(&before) != identity(&opened) {
        return Observation::Failed { status: "changed", errno: None };
    }
    let mut bytes = Vec::new();
    if let Err(e) = (&mut file).take(limit + 1).read_to_end(&mut bytes) {
        return failed(&e);
    }
    if bytes.len() as u64 > limit {
        return Observation::Failed { status: "limit_exceeded", errno: None };
    }
    let after = file.metadata().ok();
    let lexical = std::fs::symlink_metadata(path).ok();
    match (after, lexical) {
        (Some(a), Some(l)) if !l.file_type().is_symlink() && identity(&opened) == identity(&a) && identity(&a) == identity(&l) => {
            match String::from_utf8(bytes) {
                Ok(text) => Observation::Read { text, mode: a.mode(), owner: a.uid() },
                Err(_) => Observation::Failed { status: "unreadable", errno: Some("unknown_io_error") },
            }
        }
        _ => Observation::Failed { status: "changed", errno: None },
    }
}

/// 원본 `doctorErrno`를 `std::io::Error`에서 얻는다(자격 저장소 점검용).
pub fn io_errno(e: &std::io::Error) -> &'static str {
    errno_of(e)
}

/// 원본 `doctorMapping`.
pub fn mapping(v: Option<&Value>) -> Option<&Map<String, Value>> {
    match v {
        Some(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// 원본 `doctorCheck`: 결과 키가 기본 키를 덮어쓰면 제자리, 새 키는 뒤에.
pub fn check(id: &str, target_id: &str, result: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(id));
    m.insert("targetId".into(), json!(target_id));
    m.insert("dependsOn".into(), json!([]));
    m.insert("remediationIds".into(), json!([]));
    m.insert("evidence".into(), json!({}));
    m.insert("observedAt".into(), json!(now_iso()));
    for (k, v) in result {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

/// JS `new Date().toISOString()`.
pub fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

pub fn evidence(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

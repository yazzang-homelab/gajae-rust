//! 관리형 세션 범위 해석과 읽기 전용 후보 훑기. 원본 `session/internal/managed-session-scope.ts`의
//! `resolveManagedScope`(771-877)·`listManagedCandidates`(1968-2060)·`preflightCandidate`/`inspectCandidate`(1105-1197)·
//! `legacyDirectoryNames`(951-992)·`retiredTargetKeys`(6458-6485)·`receiptMatches`(2154-2290)와
//! `session/internal/managed-session-storage.ts`의 `captureManagedFileNoFollow`·`inspectManagedFileNoFollow`(4029-4120)를 옮겼다.
//!
//! 쓰기는 하지 않는다(범위·이전·삭제 권한은 이 구현이 따로 쥐지 않는다). 플랫폼은 posix뿐이다.
//!
//! 원본과 다른 점:
//! - 소유자 전용 보안 검사(`verifyOwnerOnlyPathSecurity`는 네이티브)는 "소유자가 현재 사용자이고 그룹·기타 권한 비트가 없음"으로 옮겼다.
//! - 작업 폴더 신원(`canonicalExistingDirectoryIdentity`, 네이티브)은 `realpath` + 디렉터리 확인이다. 실패 코드는
//!   `not_found`/`not_directory`/`access_denied`/`not_utf8`/`io_error`.
//! - 이전 영수증의 원본 산출물 정리 대기(`sourceArtifactCleanup`, 네이티브 트리 스냅샷으로 검증) 단계는 검증하지 못해
//!   그런 영수증은 맞지 않는 것으로 본다(옛 후보가 그대로 보인다 = 안전한 쪽).

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use gjc_session::paths::{legacy_session_dir_name, managed_scope_binding_line, session_scope_digest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HEADER_MAX_BYTES: u64 = 64 * 1024;
const MAX_DISCOVERED_LEGACY_DIRECTORIES: usize = 256;
const INTERNAL_DIRECTORY: &str = ".gjc-managed-session-internal";
const BINDING_FILE: &str = ".gjc-managed-session-scope.v2.json";
const ARTIFACT_MAX_DEPTH: usize = 32;
const ARTIFACT_MAX_FILES: usize = 50_000;
const ARTIFACT_MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
const ARTIFACT_MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

/// 원본 `ManagedScope`의 이 구현 몫.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    pub sessions_root: PathBuf,
    pub canonical_cwd: String,
    pub legacy_lexical_cwd: String,
    pub directory_path: PathBuf,
}

/// 원본 `ManagedScopeErrorCode` 하나(메시지는 응답에 실리지 않는다).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScopeError(pub &'static str);

/// 파일 하나의 신원(원본 `ManagedFileSnapshot.identity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileId {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

impl FileId {
    fn of(m: &fs::Metadata) -> FileId {
        FileId {
            dev: m.dev(),
            ino: m.ino(),
            nlink: m.nlink(),
            size: m.size(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        }
    }
}

/// 원본 `LogicalSessionCandidate` 중 쓰는 칸.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub session_id: String,
    pub path: String,
    pub cwd: String,
    pub legacy: bool,
    pub id: FileId,
    pub sha256: String,
}

impl Candidate {
    /// 밀리초 수정 시각(`BigIntStats.mtimeMs`를 `Number`로 바꾼 값 = 나노초를 밀리초로 내림).
    pub(crate) fn mtime_ms(&self) -> i128 {
        self.id.mtime_ns.div_euclid(1_000_000)
    }
}

pub(crate) enum Listing {
    Complete { owned: Vec<Candidate>, invalid: Vec<(String, Option<String>)> },
    Error(&'static str),
}

// ---- 파일 읽기(원본 managed-session-storage.ts) ----

fn source_changed() -> io::Error {
    io::Error::other("source_changed")
}

fn is_source_changed(e: &io::Error) -> bool {
    e.to_string() == "source_changed"
}

fn open_no_follow(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
}

fn same_named(file: &File, path: &Path, before: &FileId) -> io::Result<()> {
    if FileId::of(&file.metadata()?) != *before {
        return Err(source_changed());
    }
    let named = fs::symlink_metadata(path)?;
    if !named.is_file() || FileId::of(&named) != *before {
        return Err(source_changed());
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `captureManagedFileNoFollowLimit`(`rejectOversized=false`): 앞쪽 `max`바이트까지 읽고, 읽는 동안 신원이 변하지 않아야 한다.
fn capture_no_follow(path: &Path, max: Option<u64>) -> io::Result<(Vec<u8>, FileId, String)> {
    let file = open_no_follow(path)?;
    let meta = file.metadata()?;
    let before = FileId::of(&meta);
    if !meta.is_file() || before.nlink > 1 {
        return Err(source_changed());
    }
    let take = max.map_or(before.size, |m| m.min(before.size));
    let mut bytes = vec![0u8; take as usize];
    let mut offset = 0usize;
    while offset < bytes.len() {
        let n = file.read_at(&mut bytes[offset..], offset as u64)?;
        if n == 0 {
            return Err(source_changed());
        }
        offset += n;
    }
    same_named(&file, path, &before)?;
    let sha = hex(&Sha256::digest(&bytes));
    Ok((bytes, before, sha))
}

pub(crate) fn capture_full(path: &Path) -> io::Result<(Vec<u8>, FileId, String)> {
    capture_no_follow(path, None)
}

/// 원본 `inspectManagedFileNoFollow`: 파일 전체를 한 번 흘려 해시하고 앞 `prefix_limit`바이트만 남긴다.
fn inspect_no_follow(path: &Path, prefix_limit: u64) -> io::Result<(Vec<u8>, FileId, String)> {
    use std::io::Read;
    let mut file = open_no_follow(path)?;
    let meta = file.metadata()?;
    let before = FileId::of(&meta);
    if !meta.is_file() || before.nlink > 1 {
        return Err(source_changed());
    }
    let mut prefix = Vec::with_capacity(before.size.min(prefix_limit) as usize);
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
        let room = (before.size.min(prefix_limit) as usize).saturating_sub(prefix.len());
        prefix.extend_from_slice(&chunk[..n.min(room)]);
        total += n as u64;
    }
    if total != before.size {
        return Err(source_changed());
    }
    same_named(&file, path, &before)?;
    Ok((prefix, before, hex(&hasher.finalize())))
}

// ---- 작업 폴더 신원·경로 ----

/// 원본 `canonicalExistingDirectoryIdentity`의 이 구현 몫.
pub(crate) enum Ident {
    Ok(String),
    Fail(&'static str),
}

fn io_code(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "access_denied",
        _ if e.raw_os_error() == Some(libc::ENOTDIR) => "not_directory",
        _ => "io_error",
    }
}

pub(crate) fn identity_for(cwd: &str) -> Ident {
    match fs::canonicalize(cwd) {
        Ok(real) => match fs::metadata(&real) {
            Ok(m) if m.is_dir() => match real.to_str() {
                Some(text) => Ident::Ok(text.to_string()),
                None => Ident::Fail("not_utf8"),
            },
            Ok(_) => Ident::Fail("not_directory"),
            Err(e) => Ident::Fail(io_code(&e)),
        },
        Err(e) => Ident::Fail(io_code(&e)),
    }
}

/// 원본 `path.resolve`(링크를 따라가지 않는 어휘적 절대 경로).
pub(crate) fn js_resolve(path: &str) -> PathBuf {
    crate::git::resolve(Path::new(path))
}

/// 원본 `canonicalizeTrustedPath`: 존재하는 가장 깊은 조상의 링크를 풀고 아직 없는 꼬리는 그대로 둔다.
fn canonicalize_trusted_path(target: &str) -> PathBuf {
    let mut base = js_resolve(target);
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match identity_for(&base.to_string_lossy()) {
            Ident::Ok(canonical) => {
                let mut out = PathBuf::from(canonical);
                for part in suffix.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            Ident::Fail("not_found" | "not_directory") => {
                let Some(parent) = base.parent().map(Path::to_path_buf) else { return js_resolve(target) };
                let Some(name) = base.file_name().map(std::ffi::OsString::from) else { return js_resolve(target) };
                suffix.push(name);
                base = parent;
            }
            Ident::Fail(_) => return js_resolve(target),
        }
    }
}

/// 소유자 전용 보안 확인(원본은 네이티브 `verifyOwnerOnlyPathSecurity`): 현재 사용자 소유, 그룹·기타 권한 없음.
fn owner_only(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid는 인자 없이 항상 성공한다.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

fn json_parse(bytes: &[u8]) -> Option<Value> {
    serde_json::from_str(&String::from_utf8_lossy(bytes)).ok()
}

/// 원본 `resolveManagedScope`.
pub(crate) fn resolve_scope(cwd: &str, agent_dir: &Path, sessions_root: &Path) -> Result<Scope, ScopeError> {
    let canonical_cwd = match identity_for(cwd) {
        Ident::Ok(c) => c,
        Ident::Fail("not_found") => return Err(ScopeError("cwd_missing")),
        Ident::Fail("not_directory") => return Err(ScopeError("cwd_not_directory")),
        Ident::Fail("access_denied") => return Err(ScopeError("permission_denied")),
        Ident::Fail(_) => return Err(ScopeError("identity_unavailable")),
    };
    let unavailable = ScopeError("sessions_root_unavailable");
    match fs::symlink_metadata(sessions_root) {
        Ok(m) if m.file_type().is_symlink() => return Err(unavailable),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(unavailable),
        _ => {}
    }
    let sessions_root = canonicalize_trusted_path(&sessions_root.to_string_lossy());
    let _ = canonicalize_trusted_path(&agent_dir.to_string_lossy());
    let directory_name = format!("v2-{}", session_scope_digest(&canonical_cwd));
    let scope = Scope {
        directory_path: sessions_root.join(&directory_name),
        sessions_root,
        canonical_cwd,
        legacy_lexical_cwd: js_resolve(cwd).to_string_lossy().into_owned(),
    };
    match fs::symlink_metadata(&scope.sessions_root) {
        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => return Err(unavailable),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(unavailable),
        _ => {}
    }
    match fs::symlink_metadata(&scope.directory_path) {
        Ok(m) => {
            if !m.is_dir() || m.file_type().is_symlink() || !owner_only(&m) {
                return Err(ScopeError("binding_invalid"));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(ScopeError("binding_invalid")),
    }
    validate_existing_binding(&scope)?;
    Ok(scope)
}

/// 원본 `validateExistingBinding`·`validateBindingRaw`.
fn validate_existing_binding(scope: &Scope) -> Result<(), ScopeError> {
    let raw = match capture_full(&scope.directory_path.join(BINDING_FILE)) {
        Ok((bytes, _, _)) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(ScopeError("binding_invalid")),
    };
    let invalid = ScopeError("binding_invalid");
    let Some(parsed) = json_parse(&raw) else { return Err(invalid) };
    let digest_ok = parsed.get("identityDigest").and_then(Value::as_str).is_some_and(|d| d.len() == 52 && d.bytes().all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7')));
    // 원본 `isBinding`은 여분의 키를 막지 않는다. 정식 인코딩 비교가 어차피 걸러 낸다.
    let shaped = parsed.is_object()
        && parsed.get("schemaVersion") == Some(&json!(1))
        && parsed.get("layoutVersion") == Some(&json!(2))
        && parsed.get("identityVersion") == Some(&json!(1))
        && parsed.get("platform").and_then(Value::as_str).is_some_and(|p| p == "posix" || p == "win32")
        && parsed.get("canonicalPath").is_some_and(Value::is_string)
        && digest_ok;
    if !shaped {
        return Err(invalid);
    }
    let expected_digest = session_scope_digest(&scope.canonical_cwd);
    if parsed["platform"] != "posix" || parsed["canonicalPath"].as_str() != Some(scope.canonical_cwd.as_str()) || parsed["identityDigest"].as_str() != Some(expected_digest.as_str()) {
        return Err(ScopeError("binding_conflict"));
    }
    if raw != managed_scope_binding_line(&scope.canonical_cwd).as_bytes() {
        return Err(invalid);
    }
    Ok(())
}

// ---- 레거시 디렉터리 이름 ----

/// `path.posix.relative(from, to)`(둘 다 절대 경로).
fn posix_relative(from: &Path, to: &Path) -> String {
    let parts = |p: &Path| p.components().filter_map(|c| if let Component::Normal(n) = c { Some(n.to_string_lossy().into_owned()) } else { None }).collect::<Vec<_>>();
    let (a, b) = (parts(from), parts(to));
    let common = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    let mut out: Vec<String> = vec!["..".into(); a.len() - common];
    out.extend(b[common..].iter().cloned());
    out.join("/")
}

fn relative_to(root: &Path, target: &str) -> Option<String> {
    let relative = posix_relative(root, Path::new(target));
    if relative == ".." || relative.starts_with("../") || relative.starts_with('/') { None } else { Some(relative) }
}

fn encode_relative(value: &str) -> String {
    value.chars().map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c }).collect()
}

fn push_unique(names: &mut Vec<String>, name: String) {
    if !names.contains(&name) {
        names.push(name);
    }
}

/// 원본 `legacyDirectoryNames`(posix).
fn legacy_directory_names(canonical_cwd: &str, lexical_cwd: &str, home: &Path, tmp: &Path) -> Vec<String> {
    let mut names = Vec::new();
    push_unique(&mut names, legacy_session_dir_name(canonical_cwd));
    push_unique(&mut names, legacy_session_dir_name(lexical_cwd));
    let canonical_root = |root: &Path| match identity_for(&root.to_string_lossy()) {
        Ident::Ok(c) => PathBuf::from(c),
        Ident::Fail(_) => root.to_path_buf(),
    };
    let legacy_relative = |root: &Path| relative_to(&canonical_root(root), canonical_cwd).or_else(|| relative_to(&crate::git::resolve(root), lexical_cwd));
    if let Some(home_relative) = legacy_relative(home) {
        let encoded_home = encode_relative(&home.to_string_lossy());
        let encoded_relative = encode_relative(&home_relative);
        push_unique(&mut names, format!("-{encoded_relative}"));
        push_unique(&mut names, if home_relative.is_empty() { "----".into() } else { format!("---{encoded_relative}--") });
        push_unique(&mut names, if home_relative.is_empty() { format!("--{encoded_home}--") } else { format!("--{encoded_home}-{encoded_relative}--") });
    }
    if let Some(temp_relative) = legacy_relative(tmp) {
        let tail = if temp_relative.is_empty() { String::new() } else { format!("-{}", encode_relative(&temp_relative)) };
        push_unique(&mut names, format!("-tmp{tail}"));
        push_unique(&mut names, format!("---tmp{tail}--"));
    }
    names
}

/// 원본 `os.tmpdir()`.
fn node_tmpdir() -> PathBuf {
    let raw = ["TMPDIR", "TMP", "TEMP"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_else(|| "/tmp".into());
    PathBuf::from(if raw.len() > 1 { raw.trim_end_matches('/').to_string() } else { raw })
}

fn discovered_legacy_names(scope: &Scope, home: &Path) -> io::Result<Vec<String>> {
    let known = legacy_directory_names(&scope.canonical_cwd, &scope.legacy_lexical_cwd, home, &node_tmpdir());
    let mut found: Vec<String> = Vec::new();
    for entry in fs::read_dir(&scope.sessions_root)?.flatten() {
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_dir && name.starts_with('-') && !name.starts_with("v2-") && name != INTERNAL_DIRECTORY {
            found.push(name);
        }
    }
    found.sort_by_key(|n| n.encode_utf16().collect::<Vec<u16>>());
    let mut out = known.clone();
    out.extend(found.into_iter().filter(|n| !known.contains(n)).take(MAX_DISCOVERED_LEGACY_DIRECTORIES));
    Ok(out)
}

// ---- 후보 훑기 ----

fn safe_session_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty() && bytes.len() <= 128 && bytes[0].is_ascii_alphanumeric() && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn diagnostic_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let stem = name.strip_suffix(".jsonl").map_or_else(|| name.clone(), str::to_string);
    safe_session_id(&stem).then_some(stem)
}

/// 머리 줄(첫 줄)에서 `{type:"session", id, cwd}`를 읽는다. 없거나 모양이 틀리면 `None`(= invalid_header).
fn parse_header(prefix: &[u8]) -> Option<(String, String)> {
    let end = prefix.iter().position(|b| *b == b'\n')?;
    let value = json_parse(&prefix[..end])?;
    let object = value.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    Some((object.get("id")?.as_str()?.to_string(), object.get("cwd")?.as_str()?.to_string()))
}

fn identity_code(fail: &str) -> String {
    if fail == "access_denied" { "permission_denied".into() } else { format!("cwd_{fail}") }
}

enum Inspection {
    Candidate(Candidate),
    Invalid(String, Option<String>),
    Foreign,
}

fn inspect_candidate(path: &Path, legacy: bool) -> Result<Candidate, String> {
    let fail = |e: &io::Error| if is_source_changed(e) { "source_changed".to_string() } else { "unreadable_candidate".to_string() };
    let (prefix, before, sha256) = inspect_no_follow(path, HEADER_MAX_BYTES).map_err(|e| fail(&e))?;
    let (session_id, cwd) = parse_header(&prefix).ok_or_else(|| "invalid_header".to_string())?;
    if let Ident::Fail(code) = identity_for(&cwd) {
        return Err(identity_code(code));
    }
    let named = fs::symlink_metadata(path).map_err(|e| fail(&e))?;
    let now = FileId::of(&named);
    if !named.is_file() || now.dev != before.dev || now.ino != before.ino || now.size != before.size || now.mtime_ns != before.mtime_ns {
        return Err("source_changed".into());
    }
    Ok(Candidate { session_id, path: path.to_string_lossy().into_owned(), cwd, legacy, id: before, sha256 })
}

fn list_directory(directory: &Path, legacy: bool, scope: &Scope) -> io::Result<Vec<Inspection>> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound || (legacy && e.raw_os_error() == Some(libc::ENAMETOOLONG)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::other("unsafe directory"));
    }
    let mut names: Vec<String> = fs::read_dir(directory)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".jsonl")).collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let path = directory.join(&name);
        // 사전 점검(원본 `preflightCandidate`): 앞 64KiB로 머리 줄과 소유 작업 폴더만 본다.
        let invalid = |code: &str| Inspection::Invalid(code.to_string(), diagnostic_id(&path));
        let (prefix, id, _) = match capture_no_follow(&path, Some(HEADER_MAX_BYTES)) {
            Ok(v) => v,
            Err(e) => {
                out.push(invalid(if is_source_changed(&e) { "source_changed" } else { "unreadable_candidate" }));
                continue;
            }
        };
        let Some((header_id, header_cwd)) = parse_header(&prefix) else {
            out.push(invalid("invalid_header"));
            continue;
        };
        if let Ident::Ok(canonical) = identity_for(&header_cwd)
            && canonical != scope.canonical_cwd
        {
            out.push(Inspection::Foreign);
            continue;
        }
        let diagnostic = safe_session_id(&header_id).then(|| header_id.clone());
        match inspect_candidate(&path, legacy) {
            Err(code) => out.push(Inspection::Invalid(code, diagnostic.or_else(|| diagnostic_id(&path)))),
            Ok(c) => {
                let same = c.session_id == header_id && c.cwd == header_cwd && c.id.dev == id.dev && c.id.ino == id.ino && c.id.nlink == id.nlink && c.id.size == id.size && c.id.mtime_ns == id.mtime_ns && c.id.ctime_ns == id.ctime_ns;
                out.push(if same { Inspection::Candidate(c) } else { Inspection::Invalid("source_changed".into(), diagnostic.or_else(|| diagnostic_id(&path))) });
            }
        }
    }
    Ok(out)
}

/// 원본 `listManagedCandidates`.
pub(crate) fn list_candidates(scope: &Scope, home: &Path) -> Listing {
    match list_inner(scope, home) {
        Ok(listing) => listing,
        Err(_) => Listing::Error("scan_failed"),
    }
}

fn list_inner(scope: &Scope, home: &Path) -> io::Result<Listing> {
    match fs::symlink_metadata(&scope.sessions_root) {
        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => return Ok(Listing::Error("unsafe_root")),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Listing::Complete { owned: vec![], invalid: vec![] }),
        Err(e) => return Err(e),
    }
    let mut owned: Vec<Candidate> = Vec::new();
    let mut invalid: Vec<(String, Option<String>)> = Vec::new();
    let mut directories: Vec<(PathBuf, bool)> = vec![(scope.directory_path.clone(), false)];
    for name in discovered_legacy_names(scope, home)? {
        directories.push((scope.sessions_root.join(name), true));
    }
    let mut seen: HashSet<String> = HashSet::new();
    for (directory, legacy) in &directories {
        for inspection in list_directory(directory, *legacy, scope)? {
            match inspection {
                Inspection::Invalid(code, id) => invalid.push((code, id)),
                Inspection::Foreign => {}
                Inspection::Candidate(c) => match identity_for(&c.cwd) {
                    Ident::Fail(code) => invalid.push((identity_code(code), safe_session_id(&c.session_id).then(|| c.session_id.clone()))),
                    Ident::Ok(canonical) if canonical != scope.canonical_cwd => {}
                    Ident::Ok(_) => {
                        if seen.insert(js_resolve(&c.path).to_string_lossy().into_owned()) {
                            owned.push(c);
                        }
                    }
                },
            }
        }
    }
    let retired = if owned.is_empty() { HashSet::new() } else { retired_target_keys(scope) };
    let visible: Vec<&Candidate> = owned.iter().filter(|c| !retired.contains(&retired_key_of(c))).collect();
    let active: Vec<Candidate> = visible
        .iter()
        .filter(|c| !c.legacy || !visible.iter().any(|dest| !dest.legacy && receipt_matches(scope, c, dest)))
        .map(|c| (*c).clone())
        .collect();
    Ok(Listing::Complete { owned: active, invalid })
}

// ---- 폐기 표지(tombstone)와 이전 영수증 ----

fn retired_key_of(c: &Candidate) -> String {
    json!([c.path, c.session_id, c.cwd, js_resolve(&c.path).to_string_lossy(), c.id.dev.to_string(), c.id.ino.to_string(), c.id.size, c.id.mtime_ns.to_string(), c.sha256]).to_string()
}

/// 원본 `retiredTargetKeys`: 폐기 표지를 읽는 도중 읽을 수 없거나 모양이 틀린 것을 만나면 거기서 멈춘다(권한을 주지 않는다).
fn retired_target_keys(scope: &Scope) -> HashSet<String> {
    let mut keys = HashSet::new();
    let directory = scope.directory_path.join(INTERNAL_DIRECTORY).join("tombstones");
    let digest = session_scope_digest(&scope.canonical_cwd);
    let Ok(read) = fs::read_dir(&directory) else { return keys };
    let mut names: Vec<String> = read.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    for name in names {
        let Ok((bytes, _, _)) = capture_full(&directory.join(&name)) else { break };
        let Some(value) = json_parse(&bytes) else { break };
        if !value.is_object() {
            continue;
        }
        let targets = value.get("targets").and_then(Value::as_array);
        if value.get("schemaVersion") != Some(&json!(2)) || value.get("state").and_then(Value::as_str) != Some("retired") || value.get("scope").and_then(Value::as_str) != Some(digest.as_str()) {
            continue;
        }
        let Some(targets) = targets else { continue };
        for target in targets {
            if let Some(key) = retired_target_key(target) {
                keys.insert(key);
            }
        }
    }
    keys
}

fn retired_target_key(target: &Value) -> Option<String> {
    let identity = target.get("identity")?.as_object()?;
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    let size = identity.get("size")?.as_f64()?;
    let size = if size.fract() == 0.0 && (0.0..9_007_199_254_740_992.0).contains(&size) { json!(size as u64) } else { json!(size) };
    Some(json!([text(target.get("path"))?, text(target.get("sessionId"))?, text(target.get("cwd"))?, text(identity.get("canonicalPath"))?, text(identity.get("dev"))?, text(identity.get("ino"))?, size, text(identity.get("mtimeNs"))?, text(identity.get("sha256"))?]).to_string())
}

/// 원본 `stableOperationName`.
fn stable_operation_name(c: &Candidate) -> String {
    let canonical = js_resolve(&c.path);
    let text = format!("{}\0{}\0{}\0{}\0{}\0{}", canonical.to_string_lossy(), c.id.dev, c.id.ino, c.id.size, c.id.mtime_ns, c.sha256);
    hex(&Sha256::digest(text.as_bytes()))
}

#[derive(Clone, PartialEq, Eq)]
enum ManifestEntry {
    Directory(String),
    File(String, String, u64),
}

/// 원본 `validateManagedArtifactTree`: 링크·여러 이름(nlink>1)·큰 파일·너무 깊거나 많은 트리는 거부한다.
fn validate_artifact_tree(root: &Path) -> io::Result<()> {
    fn visit(dir: &Path, depth: usize, entries: &mut usize, files: &mut usize, bytes: &mut u64) -> io::Result<()> {
        if depth > ARTIFACT_MAX_DEPTH {
            return Err(io::Error::other("unsafe_artifacts"));
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            *entries += 1;
            if *entries > ARTIFACT_MAX_FILES {
                return Err(io::Error::other("artifact_capacity_exceeded"));
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(io::Error::other("unsafe_artifacts"));
            }
            if meta.is_dir() {
                visit(&path, depth + 1, entries, files, bytes)?;
                continue;
            }
            if meta.nlink() > 1 || !meta.is_file() || meta.size() > ARTIFACT_MAX_FILE_BYTES {
                return Err(io::Error::other("unsafe_artifacts"));
            }
            *files += 1;
            *bytes += meta.size();
            if *files > ARTIFACT_MAX_FILES || *bytes > ARTIFACT_MAX_TOTAL_BYTES {
                return Err(io::Error::other("artifact_capacity_exceeded"));
            }
        }
        Ok(())
    }
    let meta = fs::symlink_metadata(root)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::other("unsafe_artifacts"));
    }
    visit(root, 0, &mut 0, &mut 0, &mut 0)
}

/// 원본 `artifactManifest`(산출물 폴더 = 기록 경로에서 `.jsonl`을 뗀 것). 폴더가 없으면 빈 목록.
fn artifact_manifest(transcript: &str) -> io::Result<Vec<ManifestEntry>> {
    let root = PathBuf::from(&transcript[..transcript.len().saturating_sub(6)]);
    fn walk(root: &Path, dir: &Path, out: &mut Vec<ManifestEntry>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root).map(|p| p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")).unwrap_or_default();
            if fs::symlink_metadata(&path)?.is_dir() {
                out.push(ManifestEntry::Directory(relative));
                walk(root, &path, out)?;
            } else {
                let (bytes, _, sha) = capture_full(&path)?;
                out.push(ManifestEntry::File(relative, sha, bytes.len() as u64));
            }
        }
        Ok(())
    }
    let result = validate_artifact_tree(&root).and_then(|()| {
        let mut entries = vec![ManifestEntry::Directory(String::new())];
        walk(&root, &root, &mut entries)?;
        Ok(entries)
    });
    match result {
        Ok(entries) => Ok(entries),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// 영수증 `artifactManifest` 항목 하나를 검증하고 읽는다(원본 `validManifest`).
fn parse_manifest(manifest: &Value) -> Option<Vec<ManifestEntry>> {
    manifest
        .as_array()?
        .iter()
        .map(|entry| {
            let item = entry.as_object()?;
            let path = item.get("path")?.as_str()?;
            if path.starts_with('/') || path.split(['/', '\\']).any(|p| p == "..") {
                return None;
            }
            match item.get("kind")?.as_str()? {
                "directory" => Some(ManifestEntry::Directory(path.to_string())),
                "file" => {
                    let sha = item.get("sha256")?.as_str()?;
                    if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                        return None;
                    }
                    let size = item.get("size")?.as_f64()?;
                    (size.fract() == 0.0 && (0.0..9_007_199_254_740_992.0).contains(&size)).then(|| ManifestEntry::File(path.to_string(), sha.to_string(), size as u64))
                }
                _ => None,
            }
        })
        .collect()
}

/// 원본 `receiptMatches`: 옛 위치의 `source`가 v2의 `destination`으로 이전 완료된 것을 가리키는 영수증이 있는가.
fn receipt_matches(scope: &Scope, source: &Candidate, destination: &Candidate) -> bool {
    receipt_matches_inner(scope, source, destination).unwrap_or(false)
}

fn receipt_matches_inner(scope: &Scope, source: &Candidate, destination: &Candidate) -> Option<bool> {
    let receipt_path = scope.directory_path.join(INTERNAL_DIRECTORY).join("receipts").join(format!("{}.json", stable_operation_name(source)));
    let (bytes, _, _) = capture_full(&receipt_path).ok()?;
    let record = json_parse(&bytes)?;
    if !record.is_object() {
        return Some(false);
    }
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let src = record.get("source").filter(|v| v.is_object());
    let dst = record.get("destination").filter(|v| v.is_object());
    if dst.and_then(|d| text(d, "path")).as_deref() != Some(destination.path.as_str()) || src.and_then(|s| text(s, "path")).as_deref() != Some(source.path.as_str()) || src.and_then(|s| text(s, "sha256")).as_deref() != Some(source.sha256.as_str()) {
        return Some(false);
    }
    let (src, dst) = (src?, dst?);
    let exact = |recorded: &Value, c: &Candidate| {
        let identity = recorded.get("identity");
        let field = |k: &str| identity.and_then(|i| i.get(k));
        field("dev").and_then(Value::as_str) == Some(c.id.dev.to_string().as_str())
            && field("ino").and_then(Value::as_str) == Some(c.id.ino.to_string().as_str())
            && field("size").and_then(Value::as_f64) == Some(c.id.size as f64)
            && field("mtimeNs").and_then(Value::as_str) == Some(c.id.mtime_ns.to_string().as_str())
    };
    let lineage = |recorded: &Value, c: &Candidate| {
        let identity = recorded.get("identity");
        identity.and_then(|i| i.get("dev")).and_then(Value::as_str) == Some(c.id.dev.to_string().as_str()) && identity.and_then(|i| i.get("ino")).and_then(Value::as_str) == Some(c.id.ino.to_string().as_str())
    };
    let (source_bytes, source_id, _) = capture_full(Path::new(&source.path)).ok()?;
    let (destination_bytes, destination_id, _) = capture_full(Path::new(&destination.path)).ok()?;
    let append_lineage = source_id.dev == source.id.dev
        && source_id.ino == source.id.ino
        && source_id.size == source.id.size
        && source_id.mtime_ns == source.id.mtime_ns
        && destination_id.dev == destination.id.dev
        && destination_id.ino == destination.id.ino
        && destination_bytes.len() >= source_bytes.len()
        && destination_bytes[..source_bytes.len()] == source_bytes[..];
    let manifest = parse_manifest(record.get("artifactManifest")?);
    // 산출물 정리 대기 단계가 있는 영수증은 검증하지 못한다(머리 설명 참고).
    let no_cleanup = record.get("sourceArtifactCleanup").is_none();
    let manifest_ok = manifest.as_ref().is_some_and(|expected| artifact_manifest(&destination.path).is_ok_and(|actual| expected.iter().all(|e| actual.contains(e))));
    Some(
        record.get("schemaVersion") == Some(&json!(2))
            && text(&record, "state").as_deref() == Some("committed")
            && text(&record, "policy").as_deref() == Some("copy-retain")
            && text(&record, "scope").as_deref() == Some(session_scope_digest(&scope.canonical_cwd).as_str())
            && manifest.is_some()
            && no_cleanup
            && manifest_ok
            && text(src, "sessionId").as_deref() == Some(source.session_id.as_str())
            && src.get("header").and_then(|h| text(h, "id")).as_deref() == Some(source.session_id.as_str())
            && src.get("header").and_then(|h| text(h, "cwd")).as_deref() == Some(source.cwd.as_str())
            && exact(src, source)
            && text(dst, "sessionId").as_deref() == Some(destination.session_id.as_str())
            && dst.get("header").and_then(|h| text(h, "id")).as_deref() == Some(destination.session_id.as_str())
            && dst.get("header").and_then(|h| text(h, "cwd")).as_deref() == Some(destination.cwd.as_str())
            && lineage(dst, destination)
            && append_lineage,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("work");
        fs::create_dir_all(&cwd).unwrap();
        let agent = root.path().join("agent");
        fs::create_dir_all(agent.join("sessions")).unwrap();
        (root, cwd, agent)
    }

    fn write_transcript(dir: &Path, cwd: &Path, id: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join(format!("2026-01-01T00-00-00-000Z_{id}.jsonl"));
        fs::write(&path, format!("{}\n", json!({"type": "session", "version": 5, "id": id, "cwd": cwd}))).unwrap();
        path
    }

    #[test]
    fn 범위_해석_실패_코드() {
        let (root, cwd, agent) = setup();
        let sessions = agent.join("sessions");
        assert_eq!(resolve_scope(&root.path().join("none").to_string_lossy(), &agent, &sessions).unwrap_err(), ScopeError("cwd_missing"));
        let file = root.path().join("file");
        fs::write(&file, "x").unwrap();
        assert_eq!(resolve_scope(&file.to_string_lossy(), &agent, &sessions).unwrap_err(), ScopeError("cwd_not_directory"));
        let scope = resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).unwrap();
        assert!(scope.directory_path.file_name().unwrap().to_string_lossy().starts_with("v2-"));
        // 바인딩이 다른 작업 폴더의 것이면 충돌.
        fs::create_dir_all(&scope.directory_path).unwrap();
        fs::set_permissions(&scope.directory_path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(scope.directory_path.join(BINDING_FILE), managed_scope_binding_line("/elsewhere")).unwrap();
        assert_eq!(resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).unwrap_err(), ScopeError("binding_conflict"));
        fs::write(scope.directory_path.join(BINDING_FILE), "{").unwrap();
        assert_eq!(resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).unwrap_err(), ScopeError("binding_invalid"));
        fs::write(scope.directory_path.join(BINDING_FILE), managed_scope_binding_line(&scope.canonical_cwd)).unwrap();
        assert!(resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).is_ok());
        // 그룹 권한이 열린 범위 폴더는 보안 확인 실패.
        fs::set_permissions(&scope.directory_path, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).unwrap_err(), ScopeError("binding_invalid"));
    }

    #[test]
    fn 후보_훑기는_v2와_레거시를_모으고_다른_폴더_기록은_센다() {
        let (root, cwd, agent) = setup();
        let sessions = agent.join("sessions");
        let scope = resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).unwrap();
        let v2 = write_transcript(&scope.directory_path, &cwd, "sess-v2");
        let legacy_dir = sessions.join(legacy_session_dir_name(&scope.canonical_cwd));
        let legacy = write_transcript(&legacy_dir, &cwd, "sess-legacy");
        let other = root.path().join("other");
        fs::create_dir_all(&other).unwrap();
        write_transcript(&scope.directory_path, &other, "sess-foreign");
        fs::write(scope.directory_path.join("bad.jsonl"), "not json\n").unwrap();
        let Listing::Complete { owned, invalid } = list_candidates(&scope, root.path()) else { panic!("scan") };
        let ids: Vec<&str> = owned.iter().map(|c| c.session_id.as_str()).collect();
        assert_eq!(ids, ["sess-v2", "sess-legacy"]);
        assert!(!owned[0].legacy && owned[1].legacy);
        assert_eq!(owned[0].path, v2.to_string_lossy());
        assert_eq!(owned[1].path, legacy.to_string_lossy());
        assert_eq!(invalid, vec![("invalid_header".to_string(), Some("bad".to_string()))]);
        // 폐기 표지가 가리키는 후보는 목록에서 빠진다.
        let tomb = scope.directory_path.join(INTERNAL_DIRECTORY).join("tombstones");
        fs::create_dir_all(&tomb).unwrap();
        let target = &owned[0];
        let record = json!({"schemaVersion": 2, "state": "retired", "scope": session_scope_digest(&scope.canonical_cwd), "targets": [{"path": target.path, "sessionId": target.session_id, "cwd": target.cwd, "identity": {"canonicalPath": target.path, "dev": target.id.dev.to_string(), "ino": target.id.ino.to_string(), "size": target.id.size, "mtimeNs": target.id.mtime_ns.to_string(), "sha256": target.sha256}}]});
        fs::write(tomb.join("a.json"), record.to_string()).unwrap();
        let Listing::Complete { owned, .. } = list_candidates(&scope, root.path()) else { panic!("scan") };
        assert_eq!(owned.iter().map(|c| c.session_id.as_str()).collect::<Vec<_>>(), ["sess-legacy"]);
    }

    #[test]
    fn 여러_이름을_가진_기록은_source_changed() {
        let (root, cwd, agent) = setup();
        let sessions = agent.join("sessions");
        let scope = resolve_scope(&cwd.to_string_lossy(), &agent, &sessions).unwrap();
        let path = write_transcript(&scope.directory_path, &cwd, "sess-link");
        fs::hard_link(&path, scope.directory_path.join("alias.jsonl")).unwrap();
        let Listing::Complete { owned, invalid } = list_candidates(&scope, root.path()) else { panic!("scan") };
        assert!(owned.is_empty());
        assert_eq!(invalid.len(), 2);
        assert!(invalid.iter().all(|(code, _)| code == "source_changed"));
    }
}

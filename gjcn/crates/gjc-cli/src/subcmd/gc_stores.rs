//! `gjc gc`의 저장소 어댑터 다섯 개. 원본:
//! - harness 임대·등록 항목 `harness-control-plane/gc-adapter.ts`(+`storage.ts`의 `listHarnessRootRegistriesForGc`, `session-lease.ts`)
//! - 설정 파일 잠금 `config/file-lock-gc.ts`(+`file-lock.ts`의 스테이징 이름·관찰)
//! - tmux 세션 `gjc-runtime/tmux-gc.ts`(+`session-state-sidecar.ts`의 `readTerminalRuntimeStateMarker`)
//! - `local://` 루트 `internal-urls/local-root-gc.ts`
//!   그리고 `gc-session-scope.ts`(관리형 범위 사용량).
//!
//! 원본과 다른 점(근거): 파일 잠금 제거는 원본이 네이티브 `exactRemoveDirectoryTree`(식별자 고정 삭제)를 쓰는데, 여기서는 같은 식별자
//! (루트 dev·ino, info 파일의 dev·ino·nlink·size·mtime·ctime·sha256)를 삭제 직전에 다시 읽어 같을 때만 `remove_dir_all`한다.
//! 스테이징 이름이 프로세스 세대(`i…`/`s…`)를 담고 있어도 세대 해시 비교용 네이티브 `processIncarnation`이 없으므로, 이름의 pid가
//! 살아 있으면 보존(`live_staging_name_owner`), 죽었을 때만 info 관찰로 진행한다(보존 쪽으로만 틀린다).
//! 임대 청소는 `withFileLock`(임대 변경 잠금) 없이 같은 소유자·에포크를 다시 읽어 확인한 뒤 지운다.

use super::gc::{Collected, Ctx, Outcome, Rec, STORES, io_message, is_enoent, num, os_tmpdir, path_resolve, pid_probe, pid_status_label, rec, store_error};
use super::tmux;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub trait Adapter {
    fn store(&self) -> &'static str;
    fn collect(&self, ctx: &Ctx) -> Result<Collected, String>;
    fn prune(&self, record: &Rec, ctx: &Ctx) -> Result<Outcome, String>;
}

/// 원본 `defaultGcAdapters` 순서.
pub fn adapters() -> Vec<Box<dyn Adapter>> {
    let v: Vec<Box<dyn Adapter>> = vec![
        Box::new(HarnessLeases),
        Box::new(FileLocks),
        Box::new(TmuxSessions),
        Box::new(RegistryEntries),
        Box::new(LocalRoots),
        Box::new(OwnedTempRoots(gjc_session::owned_temp_root::OwnedTempRootKind::ShellSnapshots)),
        Box::new(OwnedTempRoots(gjc_session::owned_temp_root::OwnedTempRootKind::SdkSnapshots)),
        Box::new(OwnedTempRoots(gjc_session::owned_temp_root::OwnedTempRootKind::PythonRunners)),
    ];
    debug_assert_eq!(v.iter().map(|a| a.store()).collect::<Vec<_>>(), STORES.to_vec());
    v
}

/// 원본 `fs.readdir`(Bun)은 정렬하지 않고 파일시스템이 주는 순서를 그대로 쓴다. 같은 순서를 내려고 정렬하지 않는다.
fn sorted_names(dir: &Path) -> std::io::Result<Vec<String>> {
    Ok(fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
}

fn pid_value(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

// ───────────────────────── harness 루트 등록 ─────────────────────────

pub(super) struct Registry {
    pub session_id: String,
    pub file: String,
    pub roots: Vec<(String, String)>,
    pub error: Option<String>,
}

fn registry_dir() -> PathBuf {
    if let Ok(v) = std::env::var("GJC_HARNESS_ROOT_REGISTRY_DIR") {
        let t = v.trim();
        if !t.is_empty() {
            return path_resolve(t);
        }
    }
    // SAFETY: getuid는 항상 성공한다.
    let uid = unsafe { libc::getuid() };
    Path::new(&os_tmpdir()).join(format!("gjch{uid}")).join("harness-roots")
}

/// 원본 `parseHarnessRootRegistryForGc`.
fn parse_registry(value: &Value, fallback: &str) -> Option<(String, Vec<(String, String)>)> {
    let obj = value.as_object()?;
    let session_id = obj.get("sessionId")?.as_str()?;
    let list = obj.get("roots")?.as_array()?;
    let mut roots = vec![];
    for e in list {
        let o = e.as_object()?;
        roots.push((o.get("root")?.as_str()?.to_string(), o.get("updatedAt")?.as_str()?.to_string()));
    }
    Some((if session_id.is_empty() { fallback.to_string() } else { session_id.to_string() }, roots))
}

/// 원본 `listHarnessRootRegistriesForGc`.
pub(super) fn list_registries() -> Vec<Registry> {
    let dir = registry_dir();
    let names = match sorted_names(&dir) {
        Ok(n) => n,
        Err(e) if is_enoent(&e) => return vec![],
        Err(e) => return vec![Registry { session_id: String::new(), file: dir.to_string_lossy().into_owned(), roots: vec![], error: Some(io_message(&e, "scandir", &dir.to_string_lossy())) }],
    };
    let mut out = vec![];
    for name in names.iter().filter(|n| n.ends_with(".json")) {
        let file = dir.join(name).to_string_lossy().into_owned();
        let fallback = name.trim_end_matches(".json").to_string();
        let parsed = fs::read_to_string(&file).map_err(|e| io_message(&e, "open", &file)).and_then(|raw| serde_json::from_str::<Value>(&raw).map_err(|e| format!("JSON Parse error: {e}")));
        match parsed {
            Ok(v) => match parse_registry(&v, &fallback) {
                Some((sid, roots)) => out.push(Registry { session_id: sid, file, roots, error: None }),
                None => out.push(Registry { session_id: fallback, file, roots: vec![], error: Some("malformed_registry".into()) }),
            },
            Err(message) => out.push(Registry { session_id: fallback, file, roots: vec![], error: Some(message) }),
        }
    }
    out
}

/// 원본 `assertSafeSessionId`: `/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/`.
fn safe_session_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn session_dir(root: &str, id: &str) -> Result<PathBuf, String> {
    if !safe_session_id(id) {
        return Err(format!("unsafe_session_id:{id}"));
    }
    Ok(Path::new(root).join("sessions").join(id))
}

fn registry_errors(registries: &[Registry], store: &str) -> Vec<Rec> {
    registries.iter().filter_map(|r| r.error.as_ref().map(|m| store_error(store, &r.file, m))).collect()
}

struct HarnessLeases;
struct RegistryEntries;

/// 원본 `classifyLeaseStatus`(gc 탐침 연결: dead→dead, eperm→eperm, 그 밖은 alive).
fn lease_status(lease: &Value, pid_label_dead: bool, eperm: bool) -> &'static str {
    if pid_label_dead {
        return "dead";
    }
    if eperm {
        return "epermAlive";
    }
    let expired = lease.get("expiresAt").and_then(Value::as_str).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).is_some_and(|t| t.timestamp_millis() <= super::gc::now_ms());
    if expired { "expiredAlive" } else { "live" }
}

fn read_lease(root: &str, id: &str) -> Result<Option<Value>, String> {
    let file = session_dir(root, id)?.join("lease.json");
    match fs::read_to_string(&file) {
        Ok(raw) => serde_json::from_str(&raw).map(Some).map_err(|e| format!("JSON Parse error: {e}")),
        Err(e) if is_enoent(&e) => Ok(None),
        Err(e) => Err(io_message(&e, "open", &file.to_string_lossy())),
    }
}

impl Adapter for HarnessLeases {
    fn store(&self) -> &'static str {
        "harness_leases"
    }
    fn collect(&self, _ctx: &Ctx) -> Result<Collected, String> {
        let mut out = Collected::default();
        let registries = list_registries();
        out.errors.extend(registry_errors(&registries, "harness_leases"));
        let mut roots: Vec<String> = vec![];
        for r in registries.iter().filter(|r| r.error.is_none()) {
            for (root, _) in &r.roots {
                let resolved = path_resolve(root).to_string_lossy().into_owned();
                if !roots.contains(&resolved) {
                    roots.push(resolved);
                }
            }
        }
        for root in roots {
            let sessions_dir = Path::new(&root).join("sessions");
            let entries = match sorted_names(&sessions_dir) {
                Ok(e) => e,
                Err(e) if is_enoent(&e) => continue,
                Err(e) => {
                    out.errors.push(store_error("harness_leases", &sessions_dir.to_string_lossy(), &io_message(&e, "scandir", &sessions_dir.to_string_lossy())));
                    continue;
                }
            };
            for id in entries {
                // 안전하지 않은 id는 원본에서 `try` 밖의 `sessionPaths`가 던져 어댑터 전체가 `collect` 범위 오류가 된다.
                let dir = session_dir(&root, &id)?;
                let dir_s = dir.to_string_lossy().into_owned();
                let one = (|| -> Result<Option<Rec>, String> {
                    match fs::metadata(&dir) {
                        Ok(m) if m.is_dir() => {}
                        Ok(_) => return Ok(None),
                        Err(e) => return Err(io_message(&e, "stat", &dir_s)),
                    }
                    let Some(lease) = read_lease(&root, &id)? else { return Ok(None) };
                    let pid = pid_value(lease.get("pid").unwrap_or(&Value::Null));
                    let probe = pid_probe(pid);
                    let status = lease_status(&lease, probe.dead, probe.reason == "eperm");
                    let label = pid_status_label(&probe);
                    let removable = status == "dead" && probe.dead;
                    let pid_text = super::config::js_number(pid);
                    Ok(Some(rec(vec![
                        ("store", json!("harness_leases")),
                        ("id", json!(id)),
                        ("root", json!(root)),
                        ("path", json!(dir.join("lease.json").to_string_lossy())),
                        ("pid", lease.get("pid").cloned().unwrap_or(Value::Null)),
                        ("pid_status", json!(label)),
                        ("status", json!(status)),
                        ("stale", json!(status == "dead")),
                        ("removable", json!(removable)),
                        ("action", json!("none")),
                        ("reason", json!(if removable { format!("lease owner pid {pid_text} is dead") } else { format!("lease owner pid {pid_text} is {label}; keeping") })),
                    ])))
                })();
                match one {
                    Ok(Some(r)) => out.records.push(r),
                    Ok(None) => {}
                    Err(m) => out.errors.push(store_error("harness_leases", &dir_s, &m)),
                }
            }
        }
        Ok(out)
    }
    fn prune(&self, record: &Rec, _ctx: &Ctx) -> Result<Outcome, String> {
        let root = record.get("root").and_then(Value::as_str).unwrap_or("");
        if root.is_empty() {
            return Ok(Outcome::Skipped("missing_root".into()));
        }
        let id = record.get("id").and_then(Value::as_str).unwrap_or("");
        let skip = || Ok(Outcome::Skipped("lease_not_dead_or_missing".into()));
        let Some(lease) = read_lease(root, id)? else { return skip() };
        let probe = pid_probe(pid_value(lease.get("pid").unwrap_or(&Value::Null)));
        if lease_status(&lease, probe.dead, probe.reason == "eperm") != "dead" {
            return skip();
        }
        // `reapDeadOwnerArtifacts`: 같은 소유자·에포크를 다시 읽어 확인한 뒤 control.sock·lease.json을 지운다.
        let Some(again) = read_lease(root, id)? else { return Ok(Outcome::Skipped("reaper_guard_rejected".into())) };
        if again.get("ownerId") != lease.get("ownerId") || again.get("leaseEpoch") != lease.get("leaseEpoch") {
            return Ok(Outcome::Skipped("reaper_guard_rejected".into()));
        }
        let dir = session_dir(root, id)?;
        for name in ["control.sock", "lease.json"] {
            let target = dir.join(name);
            if let Err(e) = fs::remove_file(&target)
                && !is_enoent(&e) {
                    return Err(io_message(&e, "unlink", &target.to_string_lossy()));
                }
        }
        Ok(Outcome::Removed)
    }
}

/// 레지스트리 루트 항목 목록.
type Roots = Vec<(String, String)>;

/// 원본 `splitRegistryRoots`: 세션 폴더가 있는 루트와 없는(dangling) 루트.
fn split_roots(r: &Registry) -> Result<(Roots, Roots), String> {
    let (mut live, mut dangling) = (vec![], vec![]);
    for e in &r.roots {
        let dir = session_dir(&e.0, &r.session_id)?;
        if fs::metadata(&dir).is_ok() { live.push(e.clone()) } else { dangling.push(e.clone()) }
    }
    Ok((live, dangling))
}

impl Adapter for RegistryEntries {
    fn store(&self) -> &'static str {
        "registry_entries"
    }
    fn collect(&self, _ctx: &Ctx) -> Result<Collected, String> {
        let mut out = Collected::default();
        let registries = list_registries();
        out.errors.extend(registry_errors(&registries, "registry_entries"));
        for r in registries.iter().filter(|r| r.error.is_none()) {
            match split_roots(r) {
                Ok((live, dangling)) => {
                    if dangling.is_empty() {
                        continue;
                    }
                    out.records.push(rec(vec![
                        ("store", json!("registry_entries")),
                        ("id", json!(r.session_id)),
                        ("path", json!(r.file)),
                        ("pid_status", json!("none")),
                        ("status", json!("dangling")),
                        ("stale", json!(true)),
                        ("removable", json!(true)),
                        ("action", json!("none")),
                        ("reason", json!(format!("dangling roots: {}", dangling.iter().map(|e| e.0.clone()).collect::<Vec<_>>().join(", ")))),
                        ("detail", json!(format!("{} dangling, {} live", dangling.len(), live.len()))),
                    ]));
                }
                Err(m) => out.errors.push(store_error("registry_entries", &r.file, &m)),
            }
        }
        Ok(out)
    }
    fn prune(&self, record: &Rec, _ctx: &Ctx) -> Result<Outcome, String> {
        let path = record.get("path").and_then(Value::as_str).unwrap_or("");
        if path.is_empty() {
            return Ok(Outcome::Skipped("missing_registry_path".into()));
        }
        let registries = list_registries();
        let Some(r) = registries.iter().find(|e| e.file == path).filter(|e| e.error.is_none()) else { return Ok(Outcome::Skipped("registry_not_readable".into())) };
        let (live, dangling) = split_roots(r)?;
        if dangling.is_empty() {
            return Ok(Outcome::Skipped("no_dangling_roots".into()));
        }
        if live.is_empty() {
            if let Err(e) = fs::remove_file(path)
                && !is_enoent(&e) {
                    return Err(io_message(&e, "unlink", path));
                }
        } else {
            let roots: Vec<Value> = live.iter().map(|(root, at)| json!({"root": root, "updatedAt": at})).collect();
            let text = format!("{}\n", super::config::js_json_pretty(&json!({"sessionId": r.session_id, "roots": roots})));
            let tmp = format!("{path}.tmp-{:08x}", rand_u32());
            fs::write(&tmp, text).map_err(|e| io_message(&e, "open", &tmp))?;
            fs::rename(&tmp, path).map_err(|e| io_message(&e, "rename", path))?;
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(Outcome::Removed)
    }
}

fn rand_u32() -> u32 {
    let mut b = [0u8; 4];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    u32::from_le_bytes(b)
}

// ───────────────────────── 설정 파일 잠금 ─────────────────────────

struct FileLocks;

const MAX_WALK_DEPTH: usize = 6;
const WALK_BUDGET: usize = 20_000;
const PRUNED: [&str; 7] = ["sessions", "node_modules", ".git", "blobs", "artifacts", "receipts", "events"];

fn staging_regex() -> &'static (regex::Regex, regex::Regex) {
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        (
            regex::Regex::new(r"^(?:.+\.lock|\.gjc-lock-[0-9a-f]{64})\.pending\.([1-9]\d*)\.(?:h([A-Za-z0-9_-]{16})\.)?([is][A-Za-z0-9_-]{16})\.([A-Za-z0-9_-]{16})$").unwrap(),
            regex::Regex::new(r"^(?:.+\.lock|\.gjc-lock-[0-9a-f]{64})\.pending\.([1-9]\d*)\.(?:h([A-Za-z0-9_-]{16})\.)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap(),
        )
    })
}

struct StagingName {
    pid: f64,
    host_hash: bool,
}

/// 원본 `fileLockStagingOwner`(`.removing` 접미를 떼고 현재·옛 이름을 모두 받는다).
fn staging_owner(name: &str) -> Option<StagingName> {
    let base = name.strip_suffix(".removing").unwrap_or(name);
    let (cur, legacy) = staging_regex();
    let caps = cur.captures(base).or_else(|| legacy.captures(base))?;
    let pid: f64 = caps.get(1)?.as_str().parse().ok()?;
    if pid > 9007199254740991.0 {
        return None;
    }
    Some(StagingName { pid, host_hash: caps.get(2).is_some() })
}

/// 원본 `GenericFileLockDirIdentity`.
#[derive(PartialEq, Clone, Debug)]
struct LockIdentity {
    root: (u64, u64),
    info: (u64, u64, u64, u64, i64, i64, i64, i64),
    sha: String,
}

struct Observation {
    pid: f64,
    pid_json: Value,
    timestamp: Value,
    host_qualified: bool,
    identity: LockIdentity,
}

/// 원본 `readLockInfoObservation` + `parseLockInfoBytes`(루트 디렉터리와 `info` 일반 파일을 심볼릭 링크 없이 읽고 식별자를 붙인다).
fn observe(lock_dir: &Path) -> Result<Option<Observation>, String> {
    let root = match fs::symlink_metadata(lock_dir) {
        Ok(m) if m.is_dir() => m,
        Ok(_) => return Ok(None),
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io_message(&e, "lstat", &lock_dir.to_string_lossy())),
    };
    let info_path = lock_dir.join("info");
    let m = match fs::symlink_metadata(&info_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(None),
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io_message(&e, "lstat", &info_path.to_string_lossy())),
    };
    let bytes = match fs::read(&info_path) {
        Ok(b) => b,
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io_message(&e, "open", &info_path.to_string_lossy())),
    };
    let Ok(Value::Object(o)) = serde_json::from_slice::<Value>(&bytes) else { return Ok(None) };
    let pid = o.get("pid").and_then(Value::as_f64);
    let ts = o.get("timestamp").and_then(Value::as_f64);
    let (Some(pid), Some(_)) = (pid, ts) else { return Ok(None) };
    if pid.fract() != 0.0 || pid <= 0.0 {
        return Ok(None);
    }
    let opt_str_ok = |k: &str| o.get(k).is_none_or(|v| v.as_str().is_some_and(|s| !s.is_empty()));
    if !["start_time", "start_time_format", "process_incarnation", "owner_host_id", "owner_token"].iter().all(|k| opt_str_ok(k)) {
        return Ok(None);
    }
    let sha = { use sha2::{Digest, Sha256}; Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>() };
    Ok(Some(Observation {
        pid,
        pid_json: o["pid"].clone(),
        timestamp: o["timestamp"].clone(),
        host_qualified: o.contains_key("owner_host_id"),
        identity: LockIdentity { root: (root.dev(), root.ino()), info: (m.dev(), m.ino(), m.nlink(), m.len(), m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec(), 0, 0), sha },
    }))
}

fn kept_malformed(dir: &str) -> Rec {
    rec(vec![
        ("store", json!("file_locks")),
        ("id", json!(dir)),
        ("path", json!(dir)),
        ("pid_status", json!("none")),
        ("status", json!("malformed")),
        ("stale", json!(false)),
        ("removable", json!(false)),
        ("action", json!("none")),
        ("reason", json!("missing_or_malformed_file_lock_info")),
    ])
}

/// 스테이징 소유자 상태: 원본 `stagingOwnerStatus`(eperm→unknown).
fn staging_status(pid: f64) -> &'static str {
    let p = pid_probe(pid);
    let l = pid_status_label(&p);
    if l == "eperm" { "unknown" } else { l }
}

struct Staging {
    pid: Option<f64>,
    status: &'static str,
    removed: bool,
    reason: String,
}

/// 원본 `inspectFileLockStagingDir`(소유자 호스트 식별자는 gc가 넘기지 않으므로 호스트 해시가 붙은 이름은 항상 보존).
fn inspect_staging(path: &Path, remove: bool) -> Result<Staging, String> {
    let kept = |pid: Option<f64>, status: &'static str, reason: &str| Staging { pid, status, removed: false, reason: reason.into() };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(owner) = staging_owner(&name) else { return Ok(kept(None, "unknown", "unverified_staging_directory")) };
    if owner.host_hash {
        return Ok(kept(Some(owner.pid), "unknown", "host_qualified_staging_owner"));
    }
    let root = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Ok(kept(None, "unknown", "enoent_already_gone")),
        Err(e) => return Err(io_message(&e, "lstat", &path.to_string_lossy())),
    };
    if !root.is_dir() {
        return Ok(kept(None, "unknown", "unverified_staging_directory"));
    }
    let name_status = staging_status(owner.pid);
    if name_status != "dead" {
        return Ok(kept(Some(owner.pid), name_status, if name_status == "alive" { "live_staging_name_owner" } else { "staging_name_owner_liveness_unknown" }));
    }
    let Some(obs) = observe(path)? else {
        // 소유자 정보가 없으면 호스트 증거가 없어 `unverified_staging_directory`로 남긴다.
        return Ok(kept(Some(owner.pid), "unknown", "unverified_staging_directory"));
    };
    if obs.identity.root != (root.dev(), root.ino()) {
        return Ok(kept(None, "unknown", "unverified_staging_directory"));
    }
    if obs.host_qualified {
        return Ok(kept(Some(obs.pid), "unknown", "host_qualified_staging_owner"));
    }
    let status = staging_status(obs.pid);
    let reason = format!("file_lock_staging_owner_{status}");
    let mut result = Staging { pid: Some(obs.pid), status, removed: false, reason };
    if status != "dead" || !remove {
        return Ok(result);
    }
    match remove_lock_dir(path, &obs.identity) {
        RemoveResult::Removed => {
            result.removed = true;
            result.reason = "removed".into();
        }
        other => result.reason = other.label().into(),
    }
    Ok(result)
}

enum RemoveResult {
    Removed,
    OwnerChanged,
    Missing,
    Failed,
}

impl RemoveResult {
    fn label(&self) -> &'static str {
        match self {
            RemoveResult::Removed => "removed",
            RemoveResult::OwnerChanged => "owner_changed",
            RemoveResult::Missing => "missing",
            RemoveResult::Failed => "cleanup_failed",
        }
    }
}

/// 원본 `removeFileLockDirForGc`: 판정한 식별자와 지금 식별자가 같을 때만 지운다(바뀌었으면 `owner_changed`).
fn remove_lock_dir(dir: &Path, expected: &LockIdentity) -> RemoveResult {
    match observe(dir) {
        Ok(None) => {
            return if fs::symlink_metadata(dir).is_err() { RemoveResult::Missing } else { RemoveResult::OwnerChanged };
        }
        Ok(Some(now)) if &now.identity == expected => {}
        _ => return RemoveResult::OwnerChanged,
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => RemoveResult::Removed,
        Err(e) if is_enoent(&e) => RemoveResult::Missing,
        Err(_) => RemoveResult::Failed,
    }
}

fn lock_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![];
    if let Ok(p) = gjc_session::Paths::from_env() {
        roots.push(p.config_root().to_path_buf());
        roots.push(p.agent_dir().to_path_buf());
    }
    // 영수증 스풀 디렉터리(`resolveReceiptSpoolDir`): 환경변수 값이 있으면 포함한다.
    if let Ok(v) = std::env::var("GJC_RECEIPT_SPOOL_DIR")
        && !v.trim().is_empty() {
            roots.push(path_resolve(v.trim()));
        }
    let mut seen: Vec<PathBuf> = vec![];
    for r in roots {
        let r = path_resolve(&r.to_string_lossy());
        if !seen.contains(&r) {
            seen.push(r);
        }
    }
    seen
}

struct Walk {
    entries: usize,
    truncated: bool,
}

fn base_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn walk_for_locks(dir: &Path, depth: usize, st: &mut Walk, found: &mut Vec<PathBuf>, errors: &mut Vec<Rec>) {
    if st.entries >= WALK_BUDGET {
        st.truncated = true;
        return;
    }
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return,
        Err(e) => {
            errors.push(store_error("file_locks", &dir.to_string_lossy(), &io_message(&e, "lstat", &dir.to_string_lossy())));
            return;
        }
    };
    st.entries += 1;
    if !meta.is_dir() {
        return;
    }
    let name = base_name(dir);
    if name.ends_with(".lock") || staging_owner(&name).is_some() {
        if !found.iter().any(|f| f == dir) {
            found.push(dir.to_path_buf());
        }
        return;
    }
    if depth >= MAX_WALK_DEPTH {
        return;
    }
    let entries = match sorted_names(dir) {
        Ok(e) => e,
        Err(e) if is_enoent(&e) => return,
        Err(e) => {
            errors.push(store_error("file_locks", &dir.to_string_lossy(), &io_message(&e, "scandir", &dir.to_string_lossy())));
            return;
        }
    };
    for entry in entries {
        if st.entries >= WALK_BUDGET {
            st.truncated = true;
            return;
        }
        if entry == "sessions" {
            walk_for_locks(&dir.join(&entry), MAX_WALK_DEPTH - 1, st, found, errors);
            continue;
        }
        if PRUNED.contains(&entry.as_str()) {
            continue;
        }
        walk_for_locks(&dir.join(&entry), depth + 1, st, found, errors);
    }
}

fn lock_record(dir: &Path) -> Result<Rec, String> {
    let ds = dir.to_string_lossy().into_owned();
    if staging_owner(&base_name(dir)).is_some() {
        let s = inspect_staging(dir, false)?;
        let mut pairs = vec![("store", json!("file_locks")), ("id", json!(ds)), ("path", json!(ds))];
        if let Some(p) = s.pid {
            pairs.push(("pid", num(p)));
        }
        pairs.extend([
            ("pid_status", json!(s.status)),
            ("status", json!("file_lock_staging_orphan")),
            ("stale", json!(s.status == "dead")),
            ("removable", json!(s.status == "dead")),
            ("action", json!("none")),
            ("reason", json!(s.reason)),
        ]);
        return Ok(rec(pairs));
    }
    let Some(obs) = observe(dir)? else { return Ok(kept_malformed(&ds)) };
    let detail = format!("timestamp={}", super::config::js_json(&obs.timestamp, None));
    if obs.host_qualified {
        return Ok(rec(vec![
            ("store", json!("file_locks")),
            ("id", json!(ds)),
            ("path", json!(ds)),
            ("pid", obs.pid_json),
            ("pid_status", json!("unknown")),
            ("status", json!("host_qualified")),
            ("stale", json!(false)),
            ("removable", json!(false)),
            ("action", json!("none")),
            ("reason", json!("host_qualified_lock_requires_owner_reclamation")),
            ("detail", json!(detail)),
        ]));
    }
    let probe = pid_probe(obs.pid);
    let label = pid_status_label(&probe);
    Ok(rec(vec![
        ("store", json!("file_locks")),
        ("id", json!(ds)),
        ("path", json!(ds)),
        ("pid", obs.pid_json),
        ("pid_status", json!(label)),
        ("status", json!(label)),
        ("stale", json!(probe.dead)),
        ("removable", json!(probe.dead)),
        ("action", json!("none")),
        ("reason", json!(if probe.dead { "file_lock_owner_pid_dead".to_string() } else { format!("file_lock_owner_pid_{label}") })),
        ("detail", json!(detail)),
    ]))
}

impl Adapter for FileLocks {
    fn store(&self) -> &'static str {
        "file_locks"
    }
    fn collect(&self, _ctx: &Ctx) -> Result<Collected, String> {
        let mut out = Collected::default();
        let mut found: Vec<PathBuf> = vec![];
        for root in lock_roots() {
            let mut st = Walk { entries: 0, truncated: false };
            walk_for_locks(&root, 0, &mut st, &mut found, &mut out.errors);
            if st.truncated {
                let r = root.to_string_lossy();
                out.warnings.push(store_error("file_locks", &r, &format!("file lock discovery capped at {WALK_BUDGET} entries for root {r} (scanned {})", st.entries)));
            }
        }
        for dir in found {
            match lock_record(&dir) {
                Ok(r) => out.records.push(r),
                Err(m) => out.errors.push(store_error("file_locks", &dir.to_string_lossy(), &m)),
            }
        }
        Ok(out)
    }
    fn prune(&self, record: &Rec, _ctx: &Ctx) -> Result<Outcome, String> {
        let dir = record.get("path").and_then(Value::as_str).or_else(|| record.get("id").and_then(Value::as_str)).unwrap_or("");
        let path = Path::new(dir);
        if staging_owner(&base_name(path)).is_some() {
            return Ok(match inspect_staging(path, true) {
                Ok(s) if s.removed => Outcome::Removed,
                Ok(s) => Outcome::Skipped(s.reason),
                Err(m) => Outcome::Failed(m),
            });
        }
        let gone = || Ok(Outcome::Skipped("lock_no_longer_dead_or_missing".into()));
        let Some(obs) = observe(path).unwrap_or(None) else { return gone() };
        if obs.host_qualified {
            return Ok(Outcome::Skipped("host_qualified_lock_requires_owner_reclamation".into()));
        }
        if !pid_probe(obs.pid).dead {
            return gone();
        }
        Ok(match remove_lock_dir(path, &obs.identity) {
            RemoveResult::OwnerChanged => Outcome::Skipped("file_lock_owner_changed_before_delete".into()),
            RemoveResult::Missing => Outcome::Skipped("lock_no_longer_dead_or_missing".into()),
            RemoveResult::Failed => Outcome::Skipped("lock_removal_denied_by_native_identity_guard".into()),
            RemoveResult::Removed => Outcome::Removed,
        })
    }
}

// ───────────────────────── local:// 루트 ─────────────────────────

struct LocalRoots;

const LOCAL_MARKER: &str = ".gjc-local-legacy-migrated-v1";
const GRACE_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const MAX_ENTRIES: usize = 20_000;

fn local_parent() -> PathBuf {
    gjc_session::owned_temp_root::resolve_temp_root(None, false).join("gjc-local")
}

fn mtime_ms(m: &fs::Metadata) -> f64 {
    m.mtime() as f64 * 1000.0 + m.mtime_nsec() as f64 / 1_000_000.0
}

/// 원본 `classify`: (status, stale, reason). 사라졌으면 `None`.
fn classify_local(dir: &Path, now: f64) -> Result<Option<(&'static str, bool, String)>, String> {
    let entries = match sorted_names(dir) {
        Ok(e) => e,
        Err(e) if is_enoent(&e) => return Ok(None),
        Err(e) => return Err(io_message(&e, "scandir", &dir.to_string_lossy())),
    };
    let extra = entries.iter().filter(|n| n.as_str() != LOCAL_MARKER).count();
    if extra > 0 {
        return Ok(Some(("in_use", false, format!("Holds {extra} entr{} beyond the marker", if extra == 1 { "y" } else { "ies" }))));
    }
    let m = fs::metadata(dir).map_err(|e| io_message(&e, "stat", &dir.to_string_lossy()))?;
    if now - mtime_ms(&m) < GRACE_MS {
        return Ok(Some(("recent", false, "Inside the grace window".into())));
    }
    Ok(Some(("marker_only", true, "Only the migration marker, past the grace window".into())))
}

impl Adapter for LocalRoots {
    fn store(&self) -> &'static str {
        "local_roots"
    }
    fn collect(&self, _ctx: &Ctx) -> Result<Collected, String> {
        let mut out = Collected::default();
        let parent = local_parent();
        let ps = parent.to_string_lossy().into_owned();
        let names = match sorted_names(&parent) {
            Ok(n) => n,
            Err(e) if is_enoent(&e) => return Ok(out),
            Err(e) => {
                out.errors.push(store_error("local_roots", &ps, &io_message(&e, "scandir", &ps)));
                return Ok(out);
            }
        };
        let now = super::gc::now_ms() as f64;
        for name in names.iter().take(MAX_ENTRIES) {
            let dir = parent.join(name);
            match classify_local(&dir, now) {
                Ok(Some((status, stale, reason))) => out.records.push(rec(vec![
                    ("store", json!("local_roots")),
                    ("id", json!(name)),
                    ("path", json!(dir.to_string_lossy())),
                    ("status", json!(status)),
                    ("stale", json!(stale)),
                    ("removable", json!(stale)),
                    ("action", json!(if stale { "would_remove" } else { "none" })),
                    ("reason", json!(reason)),
                ])),
                Ok(None) => {}
                Err(m) => out.errors.push(store_error("local_roots", &dir.to_string_lossy(), &m)),
            }
        }
        if names.len() > MAX_ENTRIES {
            out.errors.push(store_error("local_roots", &ps, &format!("Scan truncated at {MAX_ENTRIES} entries")));
        }
        Ok(out)
    }
    fn prune(&self, record: &Rec, _ctx: &Ctx) -> Result<Outcome, String> {
        let Some(dir) = record.get("path").and_then(Value::as_str).filter(|d| !d.is_empty()) else { return Ok(Outcome::Failed("Missing local root path".into())) };
        let classified = match classify_local(Path::new(dir), super::gc::now_ms() as f64) {
            Ok(c) => c,
            Err(m) => return Ok(Outcome::Failed(m)),
        };
        let Some((status, stale, _)) = classified else { return Ok(Outcome::Skipped("Local root disappeared".into())) };
        if !stale {
            return Ok(Outcome::Skipped(format!("Local root no longer eligible ({status})")));
        }
        Ok(match fs::remove_dir_all(dir) {
            Ok(()) => Outcome::Removed,
            Err(e) if is_enoent(&e) => Outcome::Removed,
            Err(e) => Outcome::Failed(io_message(&e, "rmdir", dir)),
        })
    }
}

// ───────────────────────── tmux 세션 ─────────────────────────

struct TmuxSessions;

const ORPHAN_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
const TOCTOU_SKIP: &str = "tmux_revalidation_failed_or_became_live";

fn detail_of(project: Option<&str>, branch: Option<&str>) -> Option<String> {
    let mut parts = vec![];
    if let Some(p) = project.filter(|p| !p.is_empty()) {
        parts.push(format!("project={p}"));
    }
    if let Some(b) = branch.filter(|b| !b.is_empty()) {
        parts.push(format!("branch={b}"));
    }
    if parts.is_empty() { None } else { Some(parts.join(" ")) }
}

fn tmux_rec(s: &tmux::Status, pid_status: &str, status: &str, stale: bool, reason: &str, detail: Option<String>) -> Rec {
    let mut pairs = vec![("store", json!("tmux_sessions")), ("id", json!(s.name))];
    if let Some(p) = s.project.as_deref().filter(|p| !p.is_empty()) {
        pairs.push(("path", json!(p)));
        pairs.push(("root", json!(p)));
    }
    pairs.extend([("pid_status", json!(pid_status)), ("status", json!(status)), ("stale", json!(stale)), ("removable", json!(stale)), ("action", json!("none")), ("reason", json!(reason))]);
    if let Some(d) = detail {
        pairs.push(("detail", json!(d)));
    }
    rec(pairs)
}

fn unclassified(name: &str, reason: &str, project: Option<&str>, branch: Option<&str>) -> Rec {
    let s = tmux::Status { name: name.to_string(), project: project.map(str::to_string), ..Default::default() };
    tmux_rec(&s, "none", "unclassified", false, reason, detail_of(project, branch))
}

/// 원본 `normalizePathForComparison`(POSIX): 실제 경로로 푼 뒤 비교한다.
fn equivalent_path(p: &str) -> PathBuf {
    let resolved = path_resolve(p);
    fs::canonicalize(&resolved).unwrap_or(resolved)
}

/// 원본 `readTerminalRuntimeStateMarker(...).terminal`.
fn has_terminal_marker(session_id: Option<&str>, state_file: Option<&str>, project: Option<&str>) -> bool {
    fn trimmed(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    let (Some(state_file), Some(sid), Some(cwd)) = (trimmed(state_file), trimmed(session_id), trimmed(project)) else { return false };
    if session_id != Some(sid) {
        return false;
    }
    let Ok(text) = fs::read_to_string(state_file) else { return false };
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&text) else { return false };
    let nonblank = |k: &str| o.get(k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
    let marker_ok = o.get("schema_version").and_then(Value::as_f64) == Some(1.0)
        && o.get("session_id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty() && s == s.trim())
        && matches!(o.get("state").and_then(Value::as_str), Some("ready_for_input" | "running" | "needs_user_input" | "completed" | "errored"))
        && nonblank("cwd")
        && nonblank("workdir")
        && o.get("session_file").is_some_and(|v| v.is_null() || v.as_str().is_some_and(|s| !s.trim().is_empty()));
    if !marker_ok || o["session_id"].as_str() != Some(sid) {
        return false;
    }
    let want = equivalent_path(cwd);
    if equivalent_path(o["cwd"].as_str().unwrap_or("")) != want || equivalent_path(o["workdir"].as_str().unwrap_or("")) != want {
        return false;
    }
    // 호출자는 sessionFile을 넘기지 않으므로 마커의 session_file이 null이어야 한다.
    if !o["session_file"].is_null() {
        return false;
    }
    matches!(o.get("state").and_then(Value::as_str), Some("completed" | "errored"))
}

enum WorktreeProbe {
    Has(bool),
    Failed(String),
}

fn has_live_worktree(project: &str, branch: &str) -> WorktreeProbe {
    let out = std::process::Command::new("git").args(["worktree", "list", "--porcelain"]).current_dir(project).output();
    let out = match out {
        Ok(o) => o,
        Err(e) => return WorktreeProbe::Failed(e.to_string()),
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let message = if !stderr.is_empty() {
            stderr
        } else {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if stdout.is_empty() { format!("git worktree list --porcelain failed with exit code {}", out.status.code().unwrap_or(-1)) } else { stdout }
        };
        if message.to_lowercase().contains("not a git repository") {
            return WorktreeProbe::Has(false);
        }
        return WorktreeProbe::Failed(message);
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let alt = if let Some(rest) = branch.strip_prefix("refs/heads/") { rest.to_string() } else { format!("refs/heads/{branch}") };
    let has = text.trim().split("\n\n").flat_map(|b| b.lines()).filter_map(|l| l.strip_prefix("branch ")).any(|b| b == branch || b == alt);
    WorktreeProbe::Has(has)
}

fn classify_tagged(s: &tmux::Status) -> Result<Rec, String> {
    let live = s.attached || !s.pane_pids.is_empty();
    let detail = detail_of(s.project.as_deref(), s.branch.as_deref());
    if live {
        return Ok(tmux_rec(s, "alive", "live", false, "tmux_session_attached_or_has_live_panes", detail));
    }
    if has_terminal_marker(s.session_id.as_deref(), s.session_state_file.as_deref(), s.project.as_deref()) {
        let d = format!("{} createdAt={}", detail.clone().unwrap_or_default(), s.created_at).trim().to_string();
        return Ok(tmux_rec(s, "none", "stale", true, "terminal_runtime_marker_detached_idle_session", Some(d)));
    }
    let (project, branch) = (s.project.as_deref().filter(|p| !p.is_empty()), s.branch.as_deref().filter(|b| !b.is_empty()));
    let (Some(project), Some(branch)) = (project, branch) else {
        let owned = s.name.starts_with(tmux::SESSION_PREFIX) || s.name == "gajae_code";
        let old = chrono::DateTime::parse_from_rfc3339(&s.created_at).ok().is_some_and(|t| super::gc::now_ms() - t.timestamp_millis() >= ORPHAN_MAX_AGE_MS);
        let reason = if owned && old { "metadata_less_gjc_owned_idle_orphan_missing_terminal_marker" } else { "missing_project_or_branch_tag" };
        return Ok(unclassified(&s.name, reason, project, branch));
    };
    if !Path::new(project).exists() {
        return Ok(unclassified(&s.name, "project_missing_without_terminal_marker", Some(project), Some(branch)));
    }
    match has_live_worktree(project, branch) {
        WorktreeProbe::Has(false) => Ok(unclassified(&s.name, "branch_no_worktree_without_terminal_marker", Some(project), Some(branch))),
        WorktreeProbe::Failed(m) => Err(m),
        WorktreeProbe::Has(true) => Ok(tmux_rec(s, "none", "live", false, "project_and_branch_worktree_present", detail)),
    }
}

impl Adapter for TmuxSessions {
    fn store(&self) -> &'static str {
        "tmux_sessions"
    }
    fn collect(&self, _ctx: &Ctx) -> Result<Collected, String> {
        let mut out = Collected::default();
        let sessions = match tmux::list_for_gc() {
            Ok(s) => s,
            Err(m) => {
                out.errors.push(store_error("tmux_sessions", "list_sessions", &m));
                return Ok(out);
            }
        };
        for s in &sessions.tagged {
            match classify_tagged(s) {
                Ok(r) => {
                    if r.get("removable") == Some(&Value::Bool(true)) {
                        remember_identity(s);
                    }
                    out.records.push(r)
                }
                Err(m) => {
                    out.errors.push(store_error("tmux_sessions", &s.name, &m));
                    out.records.push(unclassified(&s.name, "worktree_list_failed", s.project.as_deref(), s.branch.as_deref()));
                }
            }
        }
        for s in &sessions.untagged {
            out.records.push(unclassified(&s.name, "untagged_tmux_session", None, None));
        }
        Ok(out)
    }
    fn prune(&self, record: &Rec, _ctx: &Ctx) -> Result<Outcome, String> {
        if record.get("status").and_then(Value::as_str) != Some("stale") || record.get("removable") != Some(&Value::Bool(true)) {
            return Ok(Outcome::Skipped("not_removable_tmux_session".into()));
        }
        let name = record.get("id").and_then(Value::as_str).unwrap_or("");
        // 수집 때 붙잡아 둔 식별 태그가 없으면(태그 일부 누락) 원본처럼 재검증 실패로 건너뛴다.
        let Some(id) = collected_ids().lock().unwrap().get(name).cloned() else { return Ok(Outcome::Skipped(TOCTOU_SKIP.into())) };
        let Ok(now) = tmux::status_session(name) else { return Ok(Outcome::Skipped(TOCTOU_SKIP.into())) };
        let same = now.native_session_id.as_deref() == Some(id.native.as_str())
            && now.owner_generation.as_deref() == Some(id.generation.as_str())
            && now.session_id.as_deref() == Some(id.session_id.as_str())
            && now.session_state_file.as_deref() == Some(id.state_file.as_str())
            && now.project.as_deref() == Some(id.project.as_str())
            && now.created_at == id.created_at;
        if !same || now.attached || !now.pane_pids.is_empty() || now.profile.as_deref() != Some(tmux::PROFILE_VALUE) {
            return Ok(Outcome::Skipped(TOCTOU_SKIP.into()));
        }
        if !has_terminal_marker(now.session_id.as_deref(), now.session_state_file.as_deref(), now.project.as_deref()) {
            return Ok(Outcome::Skipped(TOCTOU_SKIP.into()));
        }
        let expected = tmux::Expected { native_session_id: &id.native, owner_generation: &id.generation, session_id: &id.session_id, session_state_file: &id.state_file, project: &id.project, created_at: &id.created_at };
        Ok(match tmux::remove_session(name, Some(&expected)) {
            Ok(_) => Outcome::Removed,
            Err(m) => Outcome::Failed(m),
        })
    }
}

/// 원본 `collectedIdentities`(WeakMap): 제거 가능으로 분류한 세션의 수집 시점 식별자.
#[derive(Clone)]
struct CollectedId {
    native: String,
    generation: String,
    session_id: String,
    state_file: String,
    project: String,
    created_at: String,
}

fn collected_ids() -> &'static std::sync::Mutex<std::collections::HashMap<String, CollectedId>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, CollectedId>>> = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

fn remember_identity(s: &tmux::Status) {
    let (Some(native), Some(generation), Some(session_id), Some(state_file), Some(project)) =
        (&s.native_session_id, &s.owner_generation, &s.session_id, &s.session_state_file, &s.project)
    else {
        return;
    };
    if s.created_at.is_empty() {
        return;
    }
    collected_ids().lock().unwrap().insert(s.name.clone(), CollectedId { native: native.clone(), generation: generation.clone(), session_id: session_id.clone(), state_file: state_file.clone(), project: project.clone(), created_at: s.created_at.clone() });
}

// ───────────────────────── 관리형 범위 사용량 ─────────────────────────

const SCOPE_LIMIT_BYTES: f64 = 512.0 * 1024.0 * 1024.0;
const SCOPE_MAX_WALK: usize = 200_000;

/// 원본 `collectGcSessionScope` + `shouldReportSessionScope`(75% 이상일 때만 보고).
pub fn session_scope_usage(ctx: &Ctx) -> Option<Value> {
    let scope = ctx.paths.session_dir(&ctx.cwd);
    let meta = fs::symlink_metadata(&scope).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let (mut bytes, mut entries, mut truncated) = (0u64, 0usize, false);
    let mut pending = vec![scope.clone()];
    'outer: while let Some(cur) = pending.pop() {
        let Ok(rd) = fs::read_dir(&cur) else { continue };
        for e in rd.flatten() {
            if entries >= SCOPE_MAX_WALK {
                truncated = true;
                break 'outer;
            }
            entries += 1;
            let full = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                pending.push(full);
            } else if ft.is_file()
                && let Ok(m) = fs::symlink_metadata(&full) {
                    bytes += m.len();
                }
        }
    }
    let total = bytes as f64;
    let status = if total > SCOPE_LIMIT_BYTES {
        "over_limit"
    } else if total >= SCOPE_LIMIT_BYTES * 0.75 {
        "approaching_limit"
    } else {
        return None;
    };
    let _ = HashSet::<u8>::new();
    Some(json!({"status": status, "path": scope.to_string_lossy(), "total_bytes": bytes, "limit_bytes": SCOPE_LIMIT_BYTES as u64, "entries": entries, "truncated": truncated}))
}

// ───────────────────────── 소유 임시 루트(shell_snapshots / sdk_snapshots / python_runners) ─────────────────────────

struct OwnedTempRoots(gjc_session::owned_temp_root::OwnedTempRootKind);

fn owned_temp_root_record_to_rec(r: gjc_session::owned_temp_root::OwnedTempRootRecord) -> Rec {
    let mut pairs = vec![
        ("store", json!(r.store)),
        ("id", json!(r.id)),
        ("path", json!(r.path.to_string_lossy())),
        ("status", json!(r.status)),
        ("stale", json!(r.stale)),
    ];
    if let Some(pid) = r.pid {
        pairs.push(("pid", json!(pid)));
    }
    if let Some(pid_status) = r.pid_status {
        pairs.push(("pid_status", json!(pid_status)));
    }
    pairs.push(("reason", json!(r.reason)));
    pairs.push(("removable", json!(r.removable)));
    pairs.push(("action", json!(r.action)));
    rec(pairs)
}

fn owned_temp_roots_collect_in(
    kind: gjc_session::owned_temp_root::OwnedTempRootKind,
    temp_root: &Path,
) -> Collected {
    let res = gjc_session::owned_temp_root::collect_owned_temp_roots(
        kind,
        temp_root,
        &gjc_session::owned_temp_root::probe_pid_default,
    );
    let mut out = Collected::default();
    for r in res.records {
        out.records.push(owned_temp_root_record_to_rec(r));
    }
    for w in res.warnings {
        out.warnings.push(store_error(&w.store, &w.scope, &w.message));
    }
    for e in res.errors {
        out.errors.push(store_error(&e.store, &e.scope, &e.message));
    }
    out
}

impl Adapter for OwnedTempRoots {
    fn store(&self) -> &'static str {
        self.0.store_name()
    }
    fn collect(&self, _ctx: &Ctx) -> Result<Collected, String> {
        let root = gjc_session::owned_temp_root::resolve_temp_root(None, false);
        Ok(owned_temp_roots_collect_in(self.0, &root))
    }
    fn prune(&self, record: &Rec, _ctx: &Ctx) -> Result<Outcome, String> {
        let Some(dir) = record.get("path").and_then(Value::as_str).filter(|d| !d.is_empty()) else {
            return Ok(Outcome::Failed("Missing temp root path".into()));
        };
        Ok(match gjc_session::owned_temp_root::prune_owned_temp_root(
            self.0,
            Path::new(dir),
            &gjc_session::owned_temp_root::probe_pid_default,
        ) {
            gjc_session::owned_temp_root::OwnedTempRootPruneOutcome::Removed => Outcome::Removed,
            gjc_session::owned_temp_root::OwnedTempRootPruneOutcome::Skipped(s) => Outcome::Skipped(s),
            gjc_session::owned_temp_root::OwnedTempRootPruneOutcome::Error(e) => Outcome::Failed(e),
        })
    }
}

#[cfg(test)]
mod owned_temp_root_tests {
    use super::*;
    use gjc_session::owned_temp_root::{OwnedTempRootKind, current_owner_scope};

    #[test]
    fn collects_and_prunes_dead_same_scope_roots_while_keeping_live_and_unowned() {
        let tmp = tempfile::tempdir().unwrap();
        let scope = current_owner_scope().expect("linux owner scope available");
        let self_pid = std::process::id();

        // Guaranteed dead PID: 2_000_000_000 (or high unused pid) -> find a dead pid via probe
        let dead_pid = (900_000u32..950_000u32)
            .find(|&p| gjc_session::owned_temp_root::probe_pid_default(p) == gjc_session::owned_temp_root::PidProbeStatus::Dead)
            .expect("find unused pid");

        let dead_dir = tmp.path().join(format!("gjc-sdk-snapshots-{dead_pid}.{scope}-dead01"));
        let live_dir = tmp.path().join(format!("gjc-sdk-snapshots-{self_pid}.{scope}-live01"));
        let legacy_dir = tmp.path().join(format!("gjc-sdk-snapshots-{dead_pid}-legacy01"));
        fs::create_dir_all(&dead_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();
        fs::create_dir_all(&legacy_dir).unwrap();

        let collected = owned_temp_roots_collect_in(OwnedTempRootKind::SdkSnapshots, tmp.path());
        assert!(collected.errors.is_empty());
        assert_eq!(collected.records.len(), 3);

        let dead_rec = collected.records.iter().find(|r| r["id"] == json!(dead_dir.file_name().unwrap().to_str().unwrap())).unwrap();
        assert_eq!(dead_rec["status"], json!("dead"));
        assert_eq!(dead_rec["stale"], json!(true));
        assert_eq!(dead_rec["removable"], json!(true));
        assert_eq!(dead_rec["action"], json!("would_remove"));

        let live_rec = collected.records.iter().find(|r| r["id"] == json!(live_dir.file_name().unwrap().to_str().unwrap())).unwrap();
        assert_eq!(live_rec["stale"], json!(false));
        assert_eq!(live_rec["removable"], json!(false));

        let legacy_rec = collected.records.iter().find(|r| r["id"] == json!(legacy_dir.file_name().unwrap().to_str().unwrap())).unwrap();
        assert_eq!(legacy_rec["status"], json!("unowned"));
        assert_eq!(legacy_rec["stale"], json!(false));

        let adapter = OwnedTempRoots(OwnedTempRootKind::SdkSnapshots);
        let dummy_ctx = Ctx {
            cwd: tmp.path().to_path_buf(),
            paths: gjc_session::Paths::from_env().unwrap(),
        };
        assert!(matches!(adapter.prune(dead_rec, &dummy_ctx).unwrap(), Outcome::Removed));
        assert!(!dead_dir.exists());
        assert!(matches!(adapter.prune(live_rec, &dummy_ctx).unwrap(), Outcome::Skipped(_)));
        assert!(live_dir.exists());
        assert!(matches!(adapter.prune(legacy_rec, &dummy_ctx).unwrap(), Outcome::Skipped(_)));
        assert!(legacy_dir.exists());
    }
}

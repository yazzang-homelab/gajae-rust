//! `local://` 주소 풀이와 계획 모드 쓰기 가드. 원본 `internal-urls/local-protocol.ts`·`tools/plan-mode-guard.ts`·
//! `tools/path-utils.ts`의 `normalizeLocalScheme`.
//!
//! 원본과 다른 점: 루트는 늘 관리되는 세션 폴더(`<임시 폴더>/gjc-local/<세션 id>`)다. 명시한 세션 폴더(artifacts 아래)와
//! 루트의 심볼릭 링크·권한 검사, 이관 표지는 두지 않았다.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use crate::path::{lexical_normalize, resolve_path};
use gjc_core::{SessionScope, ToolError};

/// 원본 `LEGACY_MIGRATION_MARKER`: 관리되는 `local://` 루트에 남기는 이관 완료 표지 파일.
pub const LEGACY_MIGRATION_MARKER: &str = ".gjc-local-migration";

/// 원본 `ManagedLegacyLocalMigrationSource`: 관리되는 세션의 레거시 `local` 트리 유무를 동기 검사한다.
pub trait LegacyLocalMigrationSource: Send + Sync {
    /// 레거시 `local` 트리가 존재할 가능성이 있으면 `true`, ENOENT로 부재가 확정될 때만 `false`.
    fn has_legacy_source_sync(&self) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManagedRootIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn managed_root_identity(meta: &fs::Metadata) -> ManagedRootIdentity {
    ManagedRootIdentity { dev: meta.dev(), ino: meta.ino() }
}

#[cfg(not(unix))]
fn managed_root_identity(_meta: &fs::Metadata) -> ManagedRootIdentity {
    ManagedRootIdentity { dev: 0, ino: 0 }
}

static INITIALIZED_LOCAL_ROOTS: LazyLock<Mutex<HashMap<PathBuf, ManagedRootIdentity>>> = LazyLock::new(Mutex::default);
/// 원본 `legacyRetiredRoots`: 이관이 `absent\n` 또는 `verified\n`으로 끝난 고정 루트.
/// 세션 도중 루트나 부모가 지워져도(임시 청소기·`gjc gc`·수동 삭제) 동기 풀이가 다시 만들 수 있다.
static LEGACY_RETIRED_ROOTS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

fn is_settled_marker(value: &str) -> bool {
    matches!(value, "absent\n" | "verified\n" | "cleanup_pending\n")
}

fn read_marker_value_sync(local_root: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(local_root.join(LEGACY_MIGRATION_MARKER)) {
        Ok(val) => Ok(Some(val)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 원본 `writeMigrationMarker`: `wx` 배타 쓰기. 동시 초기화가 이미 정상 표지를 남겼으면(`EEXIST`) 받아들인다.
pub fn write_migration_marker_sync(marker: &Path, value: &str) -> Result<(), ToolError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    match opts.open(marker) {
        Ok(mut f) => f.write_all(value.as_bytes()).map_err(|e| ToolError::new(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = fs::read_to_string(marker).map_err(|_| ToolError::new("Unsafe local:// migration marker"))?;
            if is_settled_marker(&existing) {
                Ok(())
            } else {
                Err(ToolError::new("Unsafe local:// migration marker"))
            }
        }
        Err(e) => Err(ToolError::new(e.to_string())),
    }
}

fn remember_managed_root(local_root: &Path, expected: ManagedRootIdentity) -> Result<(), ToolError> {
    let meta = fs::symlink_metadata(local_root).map_err(|_| ToolError::new("Unsafe local:// root"))?;
    if !meta.is_dir() || meta.file_type().is_symlink() || managed_root_identity(&meta) != expected {
        return Err(ToolError::new("Unsafe local:// root"));
    }
    INITIALIZED_LOCAL_ROOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(local_root.to_path_buf(), expected);
    let marker = read_marker_value_sync(local_root).map_err(|e| ToolError::new(e.to_string()))?;
    let mut retired = LEGACY_RETIRED_ROOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if matches!(marker.as_deref(), Some("absent\n" | "verified\n")) {
        retired.insert(local_root.to_path_buf());
    } else {
        retired.remove(local_root);
    }
    Ok(())
}

/// 원본 `managedParentRemovedSync`: 고정된 관리 부모가 통째로 사라졌으면 `true`, 그 밖의 `lstat` 오류는 안전 실패.
fn managed_parent_removed_sync(local_root: &Path) -> Result<bool, ToolError> {
    let Some(parent) = local_root.parent() else { return Err(ToolError::new("Unsafe local:// root")) };
    match fs::symlink_metadata(parent) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) => Err(ToolError::new("Unsafe local:// root")),
    }
}

fn lstat_if_present_sync(target: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(target) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 원본 `assertNoPendingLegacySync`: 이관이 이미 끝난 고정 루트는 레거시 소스를 다시 기다리지 않는다.
fn assert_no_pending_legacy_sync(
    local_root: &Path,
    recorded: Option<ManagedRootIdentity>,
    source: Option<&dyn LegacyLocalMigrationSource>,
    artifacts_dir: Option<&Path>,
) -> Result<(), ToolError> {
    let legacy_retired = recorded.is_some() && LEGACY_RETIRED_ROOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(local_root);
    if !legacy_retired && source.is_some_and(LegacyLocalMigrationSource::has_legacy_source_sync) {
        return Err(ToolError::new("local:// legacy migration must complete before path resolution"));
    }
    if artifacts_dir.is_some_and(|dir| dir.join("local").exists()) {
        return Err(ToolError::new("local:// legacy migration must complete before path resolution"));
    }
    Ok(())
}

fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

/// 원본 `initializeLocalRootSyncWhenLegacyAbsent`:
/// 레거시 이관이 없을 때 관리되는 `local://` 루트를 동기 초기화하고, 세션 도중 지워진 `absent`/`verified` 루트와
/// 부모 디렉터리도 복구한다. 미완료 레거시 소스가 남아 있으면 `mkdir` 전에 실패해 표지 없는 빈 디렉터리를 남기지 않는다.
pub fn initialize_local_root_sync_when_legacy_absent(
    local_root: &Path,
    source: Option<&dyn LegacyLocalMigrationSource>,
    artifacts_dir: Option<&Path>,
) -> Result<(), ToolError> {
    let recorded = INITIALIZED_LOCAL_ROOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(local_root).copied();
    if let Some(rec) = recorded
        && !managed_parent_removed_sync(local_root)?
    {
        let parent = local_root.parent().ok_or_else(|| ToolError::new("Unsafe local:// root"))?;
        let pmeta = fs::symlink_metadata(parent).map_err(|_| ToolError::new("Unsafe local:// root"))?;
        if !pmeta.is_dir() || pmeta.file_type().is_symlink() {
            return Err(ToolError::new("Unsafe local:// root"));
        }
        if let Some(present) = lstat_if_present_sync(local_root).map_err(|_| ToolError::new("Unsafe local:// root"))? {
            if !present.is_dir() || present.file_type().is_symlink() || managed_root_identity(&present) != rec {
                return Err(ToolError::new("Unsafe local:// root"));
            }
            return Ok(());
        }
    }

    let parent = local_root.parent().ok_or_else(|| ToolError::new("Unsafe local:// root"))?;
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|e| ToolError::new(e.to_string()))?;
    }
    let parent_meta = fs::symlink_metadata(parent).map_err(|_| ToolError::new("Unsafe local:// root"))?;
    if !parent_meta.is_dir() || parent_meta.file_type().is_symlink() {
        return Err(ToolError::new("Unsafe local:// root"));
    }

    // 루트가 비어 있으면 `mkdir` 전에 미완료 레거시 소스를 먼저 확인해 빈 표지 없는 폴더를 남기지 않는다.
    if lstat_if_present_sync(local_root).map_err(|e| ToolError::new(e.to_string()))?.is_none() {
        assert_no_pending_legacy_sync(local_root, recorded, source, artifacts_dir)?;
    }

    match create_dir_0700(local_root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(ToolError::new(e.to_string())),
    }
    let root_meta = fs::symlink_metadata(local_root).map_err(|_| ToolError::new("Unsafe local:// root"))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(ToolError::new("Unsafe local:// root"));
    }

    if let Some(existing_marker) = read_marker_value_sync(local_root).map_err(|e| ToolError::new(e.to_string()))? {
        if !is_settled_marker(&existing_marker) {
            return Err(ToolError::new("Unsafe local:// migration marker"));
        }
        remember_managed_root(local_root, managed_root_identity(&root_meta))?;
        return Ok(());
    }

    assert_no_pending_legacy_sync(local_root, recorded, source, artifacts_dir)?;
    write_migration_marker_sync(&local_root.join(LEGACY_MIGRATION_MARKER), "absent\n")?;
    remember_managed_root(local_root, managed_root_identity(&root_meta))
}

/// 이관이 검증 완료(`verified\n`)된 루트를 등록한다.
pub fn mark_local_root_verified(local_root: &Path) -> Result<(), ToolError> {
    write_migration_marker_sync(&local_root.join(LEGACY_MIGRATION_MARKER), "verified\n")?;
    let meta = fs::symlink_metadata(local_root).map_err(|_| ToolError::new("Unsafe local:// root"))?;
    remember_managed_root(local_root, managed_root_identity(&meta))
}

/// 시험·초기화용으로 고정 루트 캐시를 비운다(원본 `LocalProtocolHandler.resetForTests`).
pub fn reset_local_root_cache() {
    INITIALIZED_LOCAL_ROOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    LEGACY_RETIRED_ROOTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
}

/// 원본 `normalizeLocalScheme`: `local:/x`를 `local://x`로 맞춘다.
pub fn normalize_local_scheme(p: &str) -> String {
    match p.strip_prefix("local:/") {
        Some(rest) if !rest.starts_with('/') => format!("local://{rest}"),
        _ => p.to_string(),
    }
}

pub fn is_local(p: &str) -> bool {
    normalize_local_scheme(p).starts_with("local:")
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 원본 `extractRelativePath` + `validateRelativePath`: 주소에서 루트 기준 상대 경로를 뽑는다(루트 자체는 빈 글).
pub fn local_relative(url: &str) -> Result<String, String> {
    let url = normalize_local_scheme(url);
    let rest = url.strip_prefix("local://").or_else(|| url.strip_prefix("local:")).unwrap_or(&url);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, pathname) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // 원본: 권한부(첫 조각)를 풀어 본 값이 원 글과 다르면(`%20` 등) 인코딩 오류다. 경로부만 풀린다.
    let bad = || format!("Invalid URL encoding in local:// path: {url}");
    if !host.is_empty() && percent_decode(host).is_none_or(|d| d != host) {
        return Err(bad());
    }
    let decoded = percent_decode(&pathname.replace('\\', "/")).ok_or_else(bad)?;
    let has_path = !decoded.is_empty() && decoded != "/";
    let combined = match (host.is_empty(), has_path) {
        (false, true) => format!("{host}{decoded}"),
        (false, false) => host.to_string(),
        (true, true) => decoded.get(1..).unwrap_or("").to_string(),
        (true, false) => String::new(),
    };
    if combined.is_empty() {
        return Ok(combined);
    }
    if combined.starts_with('/') {
        return Err("Absolute paths are not allowed in local:// URLs".into());
    }
    // `path.normalize` 뒤 `..`로 시작하거나 `/..`을 품으면 거부: 뿌리 위로 올라가는 `..`이 한 번이라도 있으면 거부한다.
    let (_, climbs) = combined.split('/').fold((0i64, false), |(depth, bad), part| match part {
        ".." => (depth - 1, bad || depth <= 0),
        "" | "." => (depth, bad),
        _ => (depth + 1, bad),
    });
    if climbs {
        return Err("Path traversal (..) is not allowed in local:// URLs".into());
    }
    Ok(lexical_normalize(Path::new(&combined)).to_string_lossy().into_owned())
}

/// 원본 `resolveLocalUrlToPath`.
pub fn resolve_local(scope: Option<&SessionScope>, url: &str) -> Result<PathBuf, ToolError> {
    let Some(scope) = scope else { return Err(ToolError::new("No session - local:// unavailable")) };
    let relative = local_relative(url).map_err(ToolError::new)?;
    let root = scope.local_root();
    if relative.is_empty() { Ok(root) } else { Ok(root.join(relative)) }
}

/// 원본 `resolveRawPath`.
fn resolve_raw(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<PathBuf, ToolError> {
    let normalized = normalize_local_scheme(p);
    if normalized.starts_with("local:") { resolve_local(scope, &normalized) } else { Ok(resolve_path(cwd, &normalized)) }
}

/// 원본 `resolvePlanPath`: 쓰기·고치기 대상의 절대 경로. 계획 모드에서는 계획 파일과 이름이 같은 대상(`PLAN.md`·`./PLAN.md`)을
/// 계획 파일로 돌린다.
pub fn resolve_plan_path(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<PathBuf, ToolError> {
    let resolved = resolve_raw(cwd, scope, p)?;
    let Some(plan) = scope.and_then(SessionScope::plan_file) else { return Ok(resolved) };
    let plan_resolved = resolve_raw(cwd, scope, &plan)?;
    if resolved == plan_resolved || resolved.file_name() != plan_resolved.file_name() {
        return Ok(resolved);
    }
    Ok(plan_resolved)
}

/// 원본 `enforcePlanModeWrite`(작성·수정): 계획 모드에서는 계획 파일 밖을 못 쓴다.
pub fn enforce_plan_write(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<(), ToolError> {
    let Some(plan) = scope.and_then(SessionScope::plan_file) else { return Ok(()) };
    let target = resolve_plan_path(cwd, scope, p)?;
    let plan_path = resolve_plan_path(cwd, scope, &plan)?;
    if target != plan_path {
        return Err(ToolError::new(format!("Plan mode: only the plan file may be modified ({plan}).")));
    }
    Ok(())
}

/// 원본 `enforcePlanModeWrite`(`move`·`op` 옵션 포함): 계획 모드에서는 이름 바꾸기와 삭제도 막는다. 검사 차례는 이름 바꾸기 → 삭제 → 대상이다.
pub fn enforce_plan_write_op(cwd: &Path, scope: Option<&SessionScope>, p: &str, op: &str, moved: bool) -> Result<(), ToolError> {
    if scope.and_then(SessionScope::plan_file).is_none() {
        return Ok(());
    }
    if moved {
        return Err(ToolError::new("Plan mode: renaming files is not allowed."));
    }
    if op == "delete" {
        return Err(ToolError::new("Plan mode: deleting files is not allowed."));
    }
    enforce_plan_write(cwd, scope, p)
}

/// 쓰기·고치기 도구가 쓰는 대상 풀이: 가드, 그다음 `local://`·계획 파일 돌리기를 거친 절대 경로.
pub fn target_for_write(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<PathBuf, ToolError> {
    enforce_plan_write(cwd, scope, p)?;
    resolve_plan_path(cwd, scope, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(id: &str) -> SessionScope {
        SessionScope::new(id)
    }

    #[test]
    fn local_스킴을_맞추고_상대_경로를_뽑는다() {
        assert_eq!(normalize_local_scheme("local:/PLAN.md"), "local://PLAN.md");
        assert_eq!(normalize_local_scheme("local://PLAN.md"), "local://PLAN.md");
        assert_eq!(local_relative("local://PLAN.md").unwrap(), "PLAN.md");
        assert_eq!(local_relative("local://sub/x.md").unwrap(), "sub/x.md");
        assert_eq!(local_relative("local:///a/b").unwrap(), "a/b");
        assert_eq!(local_relative("local://").unwrap(), "");
        assert_eq!(local_relative("local://d/a%20b.md").unwrap(), "d/a b.md", "경로부의 퍼센트 인코딩은 풀린다");
    }

    #[test]
    fn local_경로의_상위_이동과_깨진_인코딩은_거부한다() {
        assert_eq!(local_relative("local://../x.md").unwrap_err(), "Path traversal (..) is not allowed in local:// URLs");
        assert_eq!(local_relative("local://a/../../x").unwrap_err(), "Path traversal (..) is not allowed in local:// URLs");
        assert_eq!(local_relative("local://a/../b").unwrap(), "b");
        assert!(local_relative("local://a%20b").unwrap_err().starts_with("Invalid URL encoding"), "권한부는 풀어 본 값이 달라도 오류다");
        assert!(local_relative("local://d/a%zz").unwrap_err().starts_with("Invalid URL encoding in local:// path:"));
    }

    #[test]
    fn local_풀이는_세션_루트_밑이다_세션이_없으면_거부한다() {
        let s = scope("sid-1");
        let p = resolve_local(Some(&s), "local://PLAN.md").unwrap();
        assert!(p.ends_with("gjc-local/sid-1/PLAN.md"), "{p:?}");
        assert_eq!(resolve_local(None, "local://x").unwrap_err().0, "No session - local:// unavailable");
    }

    #[test]
    fn 계획_모드는_계획_파일_밖_쓰기를_거부하고_이름이_같으면_계획_파일로_돌린다() {
        let s = scope("sid-2");
        let cwd = Path::new("/work");
        // 계획 모드가 아니면 아무 데나 쓸 수 있다.
        assert_eq!(target_for_write(cwd, Some(&s), "other.txt").unwrap(), PathBuf::from("/work/other.txt"));
        s.set_plan_file(Some("local://PLAN.md".into()));
        let plan = resolve_local(Some(&s), "local://PLAN.md").unwrap();
        assert_eq!(target_for_write(cwd, Some(&s), "local://PLAN.md").unwrap(), plan);
        assert_eq!(target_for_write(cwd, Some(&s), "PLAN.md").unwrap(), plan);
        assert_eq!(target_for_write(cwd, Some(&s), "./PLAN.md").unwrap(), plan);
        let msg = "Plan mode: only the plan file may be modified (local://PLAN.md).";
        for denied in ["other.txt", "local://sub/x.md", "/tmp/gjc-local/other-sid/PLAN2.md"] {
            assert_eq!(target_for_write(cwd, Some(&s), denied).unwrap_err().0, msg, "{denied}");
        }
    }

    struct StubLegacySource(bool);
    impl LegacyLocalMigrationSource for StubLegacySource {
        fn has_legacy_source_sync(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn removed_root_and_parent_recover_when_legacy_retired_and_pending_legacy_fails_before_mkdir() {
        let tmp = tempfile::tempdir().unwrap();
        let managed_parent = tmp.path().join("gjc-local");
        let root = managed_parent.join("sess-recover");

        // 미완료 레거시 소스가 있으면 디렉터리를 만들지 않고 즉시 실패한다.
        let pending = StubLegacySource(true);
        let err = initialize_local_root_sync_when_legacy_absent(&root, Some(&pending), None).unwrap_err();
        assert_eq!(err.0, "local:// legacy migration must complete before path resolution");
        assert!(!root.exists(), "실패한 동기 풀이가 빈 루트 디렉터리를 남기면 안 된다");

        // 레거시 소스가 없으면 루트와 `absent\n` 표지를 만들고 retired 집합에 기록한다.
        let absent = StubLegacySource(false);
        initialize_local_root_sync_when_legacy_absent(&root, Some(&absent), None).unwrap();
        assert_eq!(fs::read_to_string(root.join(LEGACY_MIGRATION_MARKER)).unwrap(), "absent\n");

        // 동시 초기화가 같은 표지에 `wx` 쓰기를 해도 정상 표지면 성공한다.
        write_migration_marker_sync(&root.join(LEGACY_MIGRATION_MARKER), "verified\n").unwrap();

        // 세션 도중 루트와 부모가 통째로 지워져도 retired 루트는 동기 복구된다(심지어 소스가 true를 반환해도).
        fs::remove_dir_all(&managed_parent).unwrap();
        assert!(!managed_parent.exists());
        initialize_local_root_sync_when_legacy_absent(&root, Some(&pending), None).unwrap();
        assert!(root.is_dir());
        assert_eq!(fs::read_to_string(root.join(LEGACY_MIGRATION_MARKER)).unwrap(), "absent\n");

        // `verified\n`으로 이관 완료된 루트도 세션 도중 지워졌을 때 복구된다.
        let verified_root = managed_parent.join("sess-verified");
        fs::create_dir_all(&verified_root).unwrap();
        mark_local_root_verified(&verified_root).unwrap();
        fs::remove_dir_all(&verified_root).unwrap();
        initialize_local_root_sync_when_legacy_absent(&verified_root, Some(&pending), None).unwrap();
        assert!(verified_root.is_dir());

        // 깨진 표지 파일은 EEXIST여도 거부된다.
        let bad = tmp.path().join("bad-marker");
        fs::write(&bad, "corrupt").unwrap();
        assert_eq!(write_migration_marker_sync(&bad, "absent\n").unwrap_err().0, "Unsafe local:// migration marker");
    }
}

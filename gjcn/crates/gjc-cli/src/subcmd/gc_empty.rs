//! 이미 격리된 빈 `.gjc-delete-*` 영수증 정리. 원본 `gjc-runtime/empty-delete-gc.ts`(수집·정리)와 `gc-runtime.ts`의
//! `preflightEmptyDeleteRoot`(497)·`collectEmptyDeleteReceiptsForGc`(517)·`runGjcGcCommand`의 피연산자 검증(609~660),
//! 텍스트는 `gc-render.ts`(86~108).
//!
//! 원본과 다른 점(근거): 원본의 `exactUnlinkDirect`(네이티브, 식별자 고정 + 비공개 격리 이름 rename 후 unlink)는 없다. 같은 식별자
//! (dev·ino·nlink·size·mtimeNs·부모 dev/ino)를 삭제 직전에 다시 읽어 같을 때만 `unlink`한다. 네이티브가 남기는 `retainedPaths`는
//! 이 경로에서 생기지 않는다. 빈 산출물 제거 루트의 "항목 0개" 증명도 네이티브 스냅샷 대신 `read_dir`로 확인한다(제거는 비재귀 `rmdir`라서 경쟁 시 실패한다).

use super::gc::{io_message, is_enoent, path_resolve};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const EMPTY_FILE_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn receipt_re() -> &'static regex::Regex {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"^\.gjc-delete-session-state-lock-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.json$").unwrap())
}

fn artifact_root_re() -> &'static regex::Regex {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"^\.gjc-delete-(?:gc-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}-artifacts|[0-9a-f]{64}-artifacts-[1-9]\d*)\.removing$").unwrap())
}

pub fn is_artifact_root_name(name: &str) -> bool {
    artifact_root_re().is_match(name)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Ident {
    dev: u64,
    ino: u64,
    nlink: u64,
    size: u64,
    mtime_ns: i128,
    parent_dev: u64,
    parent_ino: u64,
    sha256: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct ERec {
    root: String,
    path: String,
    action: &'static str,
    reason: String,
    identity: Option<Ident>,
    observation_only: bool,
}

pub type Collected = HashMap<String, Vec<ERec>>;

fn ident_of(m: &fs::Metadata, parent: &fs::Metadata, sha: Option<&'static str>) -> Ident {
    Ident { dev: m.dev(), ino: m.ino(), nlink: m.nlink(), size: m.len(), mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128, parent_dev: parent.dev(), parent_ino: parent.ino(), sha256: sha }
}

fn mk(root: &str, path: &str, action: &'static str, reason: &str) -> ERec {
    ERec { root: root.into(), path: path.into(), action, reason: reason.into(), identity: None, observation_only: false }
}

fn artifact_root_reason(file: &Path, m: &fs::Metadata) -> String {
    if !m.is_dir() {
        return "not_directory".into();
    }
    match fs::read_dir(file) {
        Err(e) => format!("entry_unverifiable: {}", errno_code(&e)),
        Ok(mut rd) => {
            if rd.next().is_none() { "empty_artifact_removal_root".into() } else { "non_empty".into() }
        }
    }
}

fn errno_code(e: &std::io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EACCES) => "EACCES",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::EPERM) => "EPERM",
        _ => "unknown",
    }
}

fn root_race(root: &str) -> Vec<ERec> {
    vec![mk(root, root, "skipped", "root_race")]
}

/// 원본 `collectEmptyDeleteReceipts`. 어려운 발견 오류는 `Err`.
pub fn collect_receipts(root: &str) -> Result<Vec<ERec>, String> {
    let resolved = path_resolve(root);
    let rs = resolved.to_string_lossy().into_owned();
    let root_meta = match fs::symlink_metadata(&resolved) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Ok(vec![mk(root, root, "skipped", "missing_root")]),
        Err(e) => return Err(io_message(&e, "lstat", &rs)),
    };
    if root_meta.file_type().is_symlink() {
        return Ok(vec![mk(root, root, "skipped", "symlink_root")]);
    }
    if !root_meta.is_dir() {
        return Ok(vec![mk(root, root, "skipped", "not_directory")]);
    }
    let mut names: Vec<String> = match fs::read_dir(&resolved) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(e) if is_enoent(&e) => return Ok(root_race(root)),
        Err(e) => return Err(io_message(&e, "scandir", &rs)),
    };
    names.sort();
    let same_root = |m: &fs::Metadata| m.is_dir() && m.dev() == root_meta.dev() && m.ino() == root_meta.ino();
    match fs::symlink_metadata(&resolved) {
        Ok(m) if same_root(&m) => {}
        Ok(_) => return Ok(root_race(root)),
        Err(e) if is_enoent(&e) => return Ok(root_race(root)),
        Err(e) => return Err(io_message(&e, "lstat", &rs)),
    }
    let mut records = vec![];
    for name in names {
        if name.contains('/') || name.contains('\0') || name == "." || name == ".." || (!receipt_re().is_match(&name) && !is_artifact_root_name(&name)) {
            continue;
        }
        let file: PathBuf = resolved.join(&name);
        let fs_ = file.to_string_lossy().into_owned();
        let m = match fs::symlink_metadata(&file) {
            Ok(m) => m,
            Err(e) if is_enoent(&e) => {
                records.push(mk(root, &fs_, "skipped", "raced"));
                continue;
            }
            Err(e) => return Err(io_message(&e, "lstat", &fs_)),
        };
        if m.file_type().is_symlink() {
            records.push(mk(root, &fs_, "kept", "symlink"));
            continue;
        }
        if is_artifact_root_name(&name) {
            let reason = artifact_root_reason(&file, &m);
            let mut r = mk(root, &fs_, if reason == "empty_artifact_removal_root" { "would_remove" } else { "kept" }, &reason);
            r.identity = Some(ident_of(&m, &root_meta, None));
            records.push(r);
            continue;
        }
        if !m.is_file() {
            records.push(mk(root, &fs_, "kept", "not_regular"));
            continue;
        }
        if m.len() != 0 {
            records.push(mk(root, &fs_, "kept", "non_empty"));
            continue;
        }
        if m.nlink() != 1 {
            records.push(mk(root, &fs_, "kept", "nlink"));
            continue;
        }
        let mut r = mk(root, &fs_, "would_remove", "empty_delete_receipt");
        r.identity = Some(ident_of(&m, &root_meta, Some(EMPTY_FILE_SHA256)));
        records.push(r);
    }
    match fs::symlink_metadata(&resolved) {
        Ok(m) if same_root(&m) => {}
        Ok(_) => return Ok(root_race(root)),
        Err(e) if is_enoent(&e) => return Ok(root_race(root)),
        Err(e) => return Err(io_message(&e, "lstat", &rs)),
    }
    Ok(records)
}

fn record_json(r: &ERec) -> Value {
    let mut m = Map::new();
    m.insert("root".into(), json!(r.root));
    m.insert("path".into(), json!(r.path));
    m.insert("action".into(), json!(r.action));
    m.insert("reason".into(), json!(r.reason));
    if let Some(i) = &r.identity {
        let mut im = Map::new();
        for (k, v) in [("dev", i.dev.to_string()), ("ino", i.ino.to_string()), ("nlink", i.nlink.to_string()), ("size", i.size.to_string()), ("mtimeNs", i.mtime_ns.to_string()), ("parentDev", i.parent_dev.to_string()), ("parentIno", i.parent_ino.to_string())] {
            im.insert(k.into(), json!(v));
        }
        if let Some(s) = i.sha256 {
            im.insert("sha256".into(), json!(s));
        }
        m.insert("identity".into(), Value::Object(im));
    }
    if r.observation_only {
        m.insert("observationOnly".into(), json!(true));
    }
    Value::Object(m)
}

/// 원본 `removeEmptyArtifactRoot`.
fn remove_artifact_root(r: &mut ERec) -> Option<String> {
    let Some(expected) = r.identity.clone() else {
        r.action = "kept";
        r.reason = "identity_missing".into();
        return None;
    };
    let path = PathBuf::from(&r.path);
    let attempt = (|| -> Result<Option<String>, String> {
        let parent = fs::symlink_metadata(path.parent().unwrap_or(Path::new("/"))).map_err(|e| io_message(&e, "lstat", &r.path))?;
        let m = fs::symlink_metadata(&path).map_err(|e| io_message(&e, "lstat", &r.path))?;
        if !parent.is_dir() || parent.dev() != expected.parent_dev || parent.ino() != expected.parent_ino || !m.is_dir() || m.dev() != expected.dev || m.ino() != expected.ino {
            return Ok(Some("identity_drift".into()));
        }
        let reason = artifact_root_reason(&path, &m);
        if reason != "empty_artifact_removal_root" {
            return Ok(Some(reason));
        }
        fs::remove_dir(&path).map_err(|e| io_message(&e, "rmdir", &r.path))?;
        Ok(None)
    })();
    match attempt {
        Ok(None) => {
            r.action = "removed";
            None
        }
        Ok(Some(reason)) => {
            r.action = "kept";
            r.reason = reason;
            None
        }
        Err(m) => {
            r.action = "kept";
            r.reason = format!("entry_remove_failed: {m}");
            Some(format!("{}: {}", r.path, r.reason))
        }
    }
}

/// 원본 `runEmptyDeleteGc`. `collected`가 있으면 그 관찰을 쓴다(수집→정리 사이 경쟁 방지).
pub fn run(roots: &[String], prune: bool, artifact_roots_only: bool, collected: Option<&Collected>) -> Value {
    let mut records_out: Vec<Value> = vec![];
    let (mut would, mut removed, mut kept, mut skipped) = (0, 0, 0, 0);
    let mut errors: Vec<String> = vec![];
    for root in roots {
        let result = match collected {
            Some(c) => c.get(root).cloned().ok_or_else(|| "empty_delete_collection_missing".to_string()),
            None => collect_receipts(root),
        };
        let records = match result {
            Ok(r) => r,
            Err(m) => {
                errors.push(format!("{root}: {m}"));
                continue;
            }
        };
        for mut r in records {
            let base = Path::new(&r.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if artifact_roots_only && r.path != *root && !is_artifact_root_name(&base) {
                continue;
            }
            if r.action == "would_remove" && !prune {
                r.observation_only = true;
            }
            if r.action == "skipped" && (matches!(r.reason.as_str(), "raced" | "root_race") || (r.path == *root && matches!(r.reason.as_str(), "missing_root" | "symlink_root" | "not_directory"))) {
                errors.push(format!("{}: {}", r.path, r.reason));
            }
            if r.action == "would_remove" && prune && is_artifact_root_name(&base) {
                if let Some(e) = remove_artifact_root(&mut r) {
                    errors.push(e);
                }
            } else if r.action == "would_remove" && prune {
                match r.identity.clone() {
                    None => {
                        r.action = "kept";
                        r.reason = "identity_missing".into();
                    }
                    Some(expected) => match unlink_if_same(&r.path, &expected) {
                        Unlink::Removed => r.action = "removed",
                        Unlink::Gone => {
                            r.action = "skipped";
                            r.reason = "gone".into();
                        }
                        Unlink::Drift => {
                            r.action = "kept";
                            r.reason = "identity_drift".into();
                        }
                        Unlink::Failed(code) => {
                            r.action = "kept";
                            r.reason = format!("unlink_failed:{code}");
                            errors.push(format!("{}: {}", r.path, r.reason));
                        }
                    },
                }
            }
            records_out.push(record_json(&r));
            match r.action {
                "would_remove" => would += 1,
                "removed" => removed += 1,
                "skipped" => skipped += 1,
                _ => kept += 1,
            }
        }
    }
    json!({"dry_run": !prune, "roots": roots, "records": records_out, "would_remove": would, "removed": removed, "kept": kept, "skipped": skipped, "errors": errors})
}

enum Unlink {
    Removed,
    Gone,
    Drift,
    Failed(String),
}

fn unlink_if_same(path: &str, expected: &Ident) -> Unlink {
    let p = Path::new(path);
    let m = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Unlink::Gone,
        Err(e) => return Unlink::Failed(errno_code(&e).into()),
    };
    let parent = match fs::symlink_metadata(p.parent().unwrap_or(Path::new("/"))) {
        Ok(m) => m,
        Err(e) => return Unlink::Failed(errno_code(&e).into()),
    };
    if m.file_type().is_symlink() || !m.is_file() || ident_of(&m, &parent, expected.sha256) != *expected {
        return Unlink::Drift;
    }
    match fs::remove_file(p) {
        Ok(()) => Unlink::Removed,
        Err(e) if is_enoent(&e) => Unlink::Gone,
        Err(e) => Unlink::Failed(errno_code(&e).into()),
    }
}

/// 원본 `collectEmptyDeleteReceiptsForGc`: 모든 루트를 한 번에 읽기 전용으로 모은다(수집한 관찰은 정리에서 재사용).
pub fn collect_for_gc(roots: &[String]) -> (Value, Collected) {
    let mut collected = Collected::new();
    for root in roots {
        if let Ok(records) = collect_receipts(root) {
            collected.insert(root.clone(), records);
        }
    }
    // 수집이 실패한 루트는 `collected`에 없으므로 `run`이 다시 수집해 같은 오류를 보고한다.
    (run(roots, false, false, None), collected)
}

/// `gc` 명령이 먼저 하는 피연산자 검증. 오류는 `gjc gc: <메시지>` 사용 오류(상태 2)가 된다.
pub fn resolve_roots(roots: &[String], manifests: &[String]) -> Result<Vec<String>, String> {
    let mut all: Vec<String> = roots.to_vec();
    if all.iter().any(|r| r.contains('\0')) {
        return Err("root_invalid".into());
    }
    for m in manifests {
        let raw = fs::read_to_string(m).map_err(|e| format!("manifest_invalid: {}", io_message(&e, "open", m)))?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| format!("manifest_invalid: {}", json_parse_message(&raw, &e)))?;
        let Some(obj) = parsed.as_object() else { return Err("manifest_shape_invalid".into()) };
        let Some(list) = obj.get("roots").and_then(Value::as_array) else { return Err("manifest_roots_required".into()) };
        for r in list {
            match r.as_str() {
                Some(s) if !s.is_empty() && !s.contains('\0') => all.push(s.to_string()),
                _ => return Err("manifest_root_invalid".into()),
            }
        }
    }
    if all.is_empty() {
        return Err("empty_delete_receipts_requires_root_or_manifest".into());
    }
    for root in &all {
        preflight(root)?;
    }
    Ok(all)
}

/// Bun `JSON.parse` 오류 문구에 가깝게: 입력이 비었으면 `Unexpected EOF`, 아니면 serde 메시지의 앞부분.
fn json_parse_message(raw: &str, e: &serde_json::Error) -> String {
    if raw.trim().is_empty() || e.is_eof() { "JSON Parse error: Unexpected EOF".into() } else { "JSON Parse error: Unexpected identifier".into() }
}

/// 원본 `preflightEmptyDeleteRoot`.
fn preflight(root: &str) -> Result<(), String> {
    let resolved = path_resolve(root);
    let rs = resolved.to_string_lossy().into_owned();
    let m = match fs::symlink_metadata(&resolved) {
        Ok(m) => m,
        Err(e) if is_enoent(&e) => return Err(format!("{root}: missing_root")),
        Err(e) => return Err(format!("{root}: {}", io_message(&e, "lstat", &rs))),
    };
    if m.file_type().is_symlink() {
        return Err(format!("{root}: symlink_root"));
    }
    if !m.is_dir() {
        return Err(format!("{root}: not_directory"));
    }
    fs::read_dir(&resolved).map(|_| ()).map_err(|e| format!("{root}: {}", io_message(&e, "scandir", &rs)))
}

/// 원본 `buildGcReportText`의 영수증 구역.
pub fn text_lines(report: &Value) -> Vec<String> {
    let mut lines = vec![];
    let records = report["records"].as_array().cloned().unwrap_or_default();
    lines.push(format!("Empty .gjc-delete receipts ({})", records.len()));
    if records.is_empty() {
        lines.push("  (none)".into());
    } else {
        for r in &records {
            let action = r["action"].as_str().unwrap_or("");
            let action = if action == "would_remove" { "would remove" } else { action };
            lines.push(format!("  [{action}] {} :: {}", r["path"].as_str().unwrap_or(""), r["reason"].as_str().unwrap_or("")));
        }
    }
    for e in report["errors"].as_array().cloned().unwrap_or_default() {
        lines.push(format!("  [error] {}", e.as_str().unwrap_or("")));
    }
    let n = |k: &str| report[k].as_i64().unwrap_or(0);
    lines.push(format!(
        "  Summary: roots={} would_remove={} removed={} kept={} skipped={} errors={}",
        report["roots"].as_array().map(Vec::len).unwrap_or(0),
        n("would_remove"),
        n("removed"),
        n("kept"),
        n("skipped"),
        report["errors"].as_array().map(Vec::len).unwrap_or(0)
    ));
    lines.push(String::new());
    lines
}

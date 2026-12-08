//! `gjc gc [--prune|--force] [--dry-run] [--disk] [--repair-session-index] [--empty-delete-receipts --root <dir> --manifest <file>] [--json]`.
//! 원본 `commands/gc.ts`·`gjc-runtime/gc-runtime.ts`(조정자·인자·종료 코드)·`gc-render.ts`(텍스트).
//!
//! 저장소 어댑터는 `gc_stores.rs`(harness 임대·파일 잠금·tmux 세션·harness 루트 등록·`local://` 루트), 디스크 보존 축은 `gc_disk.rs`(`--disk`),
//! 빈 `.gjc-delete-*` 영수증은 `gc_empty.rs`, 세션 색인 진단은 `gc_index.rs`.
//!
//! 원본과 같게: 인자는 손 파서(`parseGcArgs`), 도움말은 `gcHelpText()`(명령 정의 도움말이 아니다 — `delegateHelp`), 종료 코드(사용 오류 2·발견 오류 1·prune 실패 1),
//! JSON 키 순서(원본 객체 삽입 순서), `gc.*` 보존 설정은 명령이 설정을 초기화하지 않으므로 원본처럼 스키마 기본값만 쓴다
//! (실측: `config.yml`의 `gc.natives.keepVersions`가 `gc` 명령에 반영되지 않는다).
//!
//! 원본과 다른 점(근거): 원본의 네이티브 `exactUnlink`·`exactRemoveDirectoryTree`·`snapshotDirectoryTree`(식별자 고정 삭제)는 이 구현에 없다 —
//! 삭제 직전에 같은 식별자(dev·ino·크기·mtime·nlink)를 다시 확인하는 표준 `unlink`·`remove_dir_all`로 대신한다.
//! 파일 잠금·임대 변경 잠금(`withFileLock`) 대신 삭제 직전 재검증만 한다. 관리형 세션 영수증(`v2-*` 폴더의 retirement receipt)과
//! 작업 산출물 소유자(`task-artifact-owner`) 정리는 이 구현이 만들지 않는 상태라 발견하지 않는다.

use super::gc_disk;
use super::gc_empty;
use super::gc_index;
use super::gc_stores;
use super::{CliParseError, CommandDef, FlagDef, Io};
use gjc_session::Paths;
use serde_json::{Map, Value, json};
use std::path::{Component, Path, PathBuf};

pub(super) type Rec = Map<String, Value>;

pub const STORES: [&str; 8] = [
    "harness_leases",
    "file_locks",
    "tmux_sessions",
    "registry_entries",
    "local_roots",
    "shell_snapshots",
    "sdk_snapshots",
    "python_runners",
];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("gc", "Garbage-collect stale GJC session/PID records (dry-run by default)");
    d.strict = false;
    d.delegate_help = true;
    d.flags = vec![
        FlagDef::boolean("json", "Emit machine-readable JSON").char('j').default("false"),
        FlagDef::boolean("prune", "Remove stale records (default: report only)").default("false"),
        FlagDef::boolean("force", "Alias for --prune (eligible records only)").default("false"),
        FlagDef::boolean("dry-run", "Force report-only mode").default("false"),
        FlagDef::boolean("disk", "Also report on-disk retention (sessions, blobs, artifacts, natives, backups)").default("false"),
        FlagDef::boolean("repair-session-index", "Quarantine a corrupt session-index suffix and retain its valid prefix").default("false"),
        FlagDef::boolean("empty-delete-receipts", "Report (and with --prune, prune) empty .gjc-delete-* receipts under --root/--manifest").default("false"),
        FlagDef::string("root", "Operand root for --empty-delete-receipts (repeatable)").multiple(),
        FlagDef::string("manifest", "JSON {\"roots\":[...]} file for --empty-delete-receipts (repeatable)").multiple(),
    ];
    d.examples = vec![
        "gjc gc",
        "gjc gc --json",
        "gjc gc --prune",
        "gjc gc --prune --json",
        "gjc gc --disk",
        "gjc gc --disk --json",
        "gjc gc --disk --prune",
        "gjc gc --repair-session-index --json",
        "gjc gc --empty-delete-receipts --root ~/.gjc/agent/session-states",
        "gjc gc --empty-delete-receipts --manifest receipts-manifest.json --prune --json",
    ];
    d
}

// ───────────────────────────── 공용 보조 ─────────────────────────────

/// 어댑터에 넘기는 실행 맥락(원본 `GcContext`: probe·force·env·cwd).
pub struct Ctx {
    pub cwd: PathBuf,
    pub paths: Paths,
}

pub enum Outcome {
    Removed,
    Skipped(String),
    Failed(String),
}

/// 어댑터가 돌려주는 수집 결과(원본 `GcCollectResult`).
#[derive(Default)]
pub struct Collected {
    pub records: Vec<Rec>,
    pub errors: Vec<Rec>,
    pub warnings: Vec<Rec>,
}

pub fn rec(pairs: Vec<(&str, Value)>) -> Rec {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    m
}

pub fn store_error(store: &str, scope: &str, message: &str) -> Rec {
    rec(vec![("store", json!(store)), ("scope", json!(scope)), ("message", json!(message))])
}

/// JS 숫자를 JSON으로: 정수값이면 정수로(`0`이 `0.0`이 되지 않게).
pub fn num(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.0e15 { Value::from(n as i64) } else { Value::from(n) }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Node `os.tmpdir()`: `TMPDIR`·`TMP`·`TEMP`, 없으면 `/tmp`(끝 `/` 제거).
pub fn os_tmpdir() -> String {
    for key in ["TMPDIR", "TMP", "TEMP"] {
        if let Ok(v) = std::env::var(key)
            && !v.is_empty() {
                return if v.len() > 1 { v.trim_end_matches('/').to_string() } else { v };
            }
    }
    "/tmp".to_string()
}

/// Node `path.resolve`(POSIX): 절대 경로로 만들고 `.`·`..`·중복 `/`를 정리한다.
pub fn path_resolve(p: &str) -> PathBuf {
    let base = if p.starts_with('/') { PathBuf::from("/") } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")) };
    let mut out = base;
    for comp in Path::new(p).components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
            _ => {}
        }
    }
    out
}

/// JS `String(error)`가 만드는 `ENOENT: no such file or directory, <syscall> '<path>'` 꼴(Bun).
pub fn io_message(err: &std::io::Error, syscall: &str, path: &str) -> String {
    let (code, text) = match err.raw_os_error() {
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        _ => return err.to_string(),
    };
    format!("{code}: {text}, {syscall} '{path}'")
}

pub fn is_enoent(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(libc::ENOENT)
}

/// 원본 `gcPidProbe`: `dead`는 ESRCH뿐이고 나머지는 모두 보존(fail-closed).
pub struct Probe {
    pub dead: bool,
    /// `alive`·`eperm`·`unknown`(보존일 때만).
    pub reason: &'static str,
}

pub fn pid_probe(pid: f64) -> Probe {
    if !pid.is_finite() || pid.fract() != 0.0 || pid <= 0.0 {
        return Probe { dead: false, reason: "unknown" };
    }
    if pid > i32::MAX as f64 {
        return Probe { dead: false, reason: "unknown" };
    }
    // SAFETY: 신호 0은 프로세스 존재 확인만 한다.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return Probe { dead: false, reason: "alive" };
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Probe { dead: true, reason: "" },
        Some(libc::EPERM) => Probe { dead: false, reason: "eperm" },
        _ => Probe { dead: false, reason: "unknown" },
    }
}

/// 원본 `gcPidStatusLabel`.
pub fn pid_status_label(p: &Probe) -> &'static str {
    if p.dead { "dead" } else { p.reason }
}

// ───────────────────────────── 인자 ─────────────────────────────

struct GcArgs {
    json: bool,
    prune: bool,
    repair: bool,
    disk: bool,
    help: bool,
    empty_delete: bool,
    roots: Vec<String>,
    manifests: Vec<String>,
}

/// 원본 `parseGcArgs`. 오류는 `GcUsageError` 메시지.
fn parse_args(argv: &[String]) -> Result<GcArgs, String> {
    let mut a = GcArgs { json: false, prune: false, repair: false, disk: false, help: false, empty_delete: false, roots: vec![], manifests: vec![] };
    let mut dry_run = false;
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        match arg {
            "--json" | "-j" => a.json = true,
            "--prune" | "--force" => a.prune = true,
            "--repair-session-index" => a.repair = true,
            "--disk" => a.disk = true,
            "--dry-run" => dry_run = true,
            "--help" | "-h" => a.help = true,
            "--empty-delete-receipts" => a.empty_delete = true,
            "--root" | "--manifest" => {
                i += 1;
                // 뒤따르는 옵션 토큰은 빠진 피연산자다. 대시로 시작하는 값은 모두 거절한다(`./-name`으로 쓴다).
                let value = argv.get(i).map(String::as_str).unwrap_or("");
                if value.is_empty() || value.starts_with('-') {
                    return Err(if arg == "--root" { "missing_root" } else { "missing_manifest" }.into());
                }
                if arg == "--root" { a.roots.push(value.to_string()) } else { a.manifests.push(value.to_string()) }
            }
            _ => return Err(format!("unknown_flag:{arg}")),
        }
        i += 1;
    }
    if a.repair && a.prune {
        return Err("repair_session_index_cannot_combine_with_prune".into());
    }
    if !a.empty_delete && (!a.roots.is_empty() || !a.manifests.is_empty()) {
        return Err("empty_delete_operands_require_feature_flag".into());
    }
    if a.repair && dry_run {
        return Err("repair_session_index_cannot_combine_with_dry_run".into());
    }
    if dry_run {
        a.prune = false;
    }
    Ok(a)
}

/// 원본 `gcHelpText()`.
pub fn help_text() -> String {
    [
        "gjc gc - garbage-collect stale GJC session/PID records",
        "",
        "USAGE",
        "  $ gjc gc [--prune|--force] [--disk] [--repair-session-index] [--empty-delete-receipts --root <dir>] [--json]",
        "",
        "FLAGS",
        "  --prune, --force  Actually remove stale records (default: dry-run report only)",
        "  --dry-run         Force report-only mode (overrides --prune/--force)",
        "  -j, --json        Emit machine-readable JSON",
        "  --repair-session-index  Explicitly quarantine a corrupt session-index suffix and retain its valid prefix",
        "  --disk            Also report on-disk retention (sessions, blobs, artifacts, natives, backups)",
        "  --empty-delete-receipts  Report/prune empty .gjc-delete-* under --root / --manifest",
        "  --root <dir>      Operand root for --empty-delete-receipts (repeatable)",
        "  --manifest <file> JSON {\"roots\":[...]} for --empty-delete-receipts (repeatable)",
        "",
        "  Operand values starting with '-' are rejected as missing operands; spell a",
        "  dash-prefixed path as ./-name. --root/--manifest without --empty-delete-receipts",
        "  is a usage error, and every supplied manifest is validated before any prune.",
        "",
        "Liveness-only: a record is removed only when its owning process is dead",
        "(ESRCH). Live / permission-denied / unknown processes are always kept.",
        "",
        "Disk retention (--disk) is a separate, opt-in axis. Without --prune it only",
        "reports reclaimable bytes per surface. Live, referenced, permission-denied or",
        "otherwise ambiguous state is always KEPT and the report says why. Session tool",
        "artifacts (`*.<tool>.log`, `.artifact-id-*`, evicted output) are reported per",
        "family. Managed worktrees under ~/.gjc/wt are never touched.",
        "",
    ]
    .join("\n")
}

fn usage_error(io: &mut Io, message: &str) {
    io.eprint(&format!("gjc gc: {message}\n"));
    io.code = 2;
}

// ───────────────────────────── 보고서 ─────────────────────────────

fn s(r: &Rec, key: &str) -> String {
    r.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn bump(by_store: &mut Map<String, Value>, store: &str, key: &str) {
    if let Some(Value::Object(m)) = by_store.get_mut(store) {
        let n = m.get(key).and_then(Value::as_i64).unwrap_or(0);
        m.insert(key.into(), json!(n + 1));
    }
}

/// 원본 `computeCounts`.
fn compute_counts(stores: &Map<String, Value>, errors: usize) -> Value {
    let mut c = [0i64; 11];
    let mut by_store = Map::new();
    for store in STORES {
        by_store.insert(store.into(), json!({"discovered": 0, "stale": 0, "would_remove": 0, "removed": 0, "failed": 0}));
    }
    for store in STORES {
        let Some(Value::Array(records)) = stores.get(store) else { continue };
        for r in records.iter().filter_map(Value::as_object) {
            c[0] += 1;
            bump(&mut by_store, store, "discovered");
            if r.get("stale") == Some(&Value::Bool(true)) {
                c[1] += 1;
                bump(&mut by_store, store, "stale");
            }
            match r.get("pid_status").and_then(Value::as_str) {
                Some("alive") => c[2] += 1,
                Some("eperm") => c[3] += 1,
                Some("unknown") => c[4] += 1,
                _ => {}
            }
            match r.get("status").and_then(Value::as_str) {
                Some("terminal_lifecycle") => c[5] += 1,
                Some("unclassified") => c[6] += 1,
                _ => {}
            }
            match r.get("action").and_then(Value::as_str) {
                Some("would_remove") => {
                    c[7] += 1;
                    bump(&mut by_store, store, "would_remove");
                }
                Some("removed") => {
                    c[8] += 1;
                    bump(&mut by_store, store, "removed");
                }
                Some("remove_failed") => {
                    c[9] += 1;
                    bump(&mut by_store, store, "failed");
                }
                _ => {}
            }
        }
    }
    c[10] = errors as i64;
    json!({"discovered": c[0], "stale": c[1], "alive": c[2], "eperm": c[3], "unknown": c[4], "terminal_lifecycle": c[5], "unclassified": c[6],
        "would_remove": c[7], "removed": c[8], "failed": c[9], "errors": c[10], "by_store": Value::Object(by_store)})
}

/// 원본 `collectGcReport`: 어댑터별 수집(오류는 `collect` 범위로 기록) → 제거 가능 표시 → 선택적 prune.
fn collect_report(ctx: &Ctx, prune: bool) -> Rec {
    let adapters = gc_stores::adapters();
    let mut stores: Map<String, Value> = Map::new();
    for st in STORES {
        stores.insert(st.into(), Value::Array(vec![]));
    }
    let mut errors: Vec<Value> = vec![];
    let mut warnings: Vec<Value> = vec![];
    for adapter in &adapters {
        match adapter.collect(ctx) {
            Ok(result) => {
                if let Some(Value::Array(list)) = stores.get_mut(adapter.store()) {
                    list.extend(result.records.into_iter().map(Value::Object));
                }
                errors.extend(result.errors.into_iter().map(Value::Object));
                warnings.extend(result.warnings.into_iter().map(Value::Object));
            }
            Err(message) => errors.push(Value::Object(store_error(adapter.store(), "collect", &message))),
        }
    }
    for st in STORES {
        if let Some(Value::Array(list)) = stores.get_mut(st) {
            for r in list.iter_mut().filter_map(Value::as_object_mut) {
                if r.get("removable") == Some(&Value::Bool(true)) {
                    r.insert("action".into(), json!("would_remove"));
                }
            }
        }
    }
    if prune {
        for st in STORES {
            let Some(adapter) = adapters.iter().find(|a| a.store() == st) else { continue };
            let Some(Value::Array(list)) = stores.get_mut(st) else { continue };
            for item in list.iter_mut() {
                let Some(r) = item.as_object_mut() else { continue };
                if r.get("removable") != Some(&Value::Bool(true)) {
                    continue;
                }
                match adapter.prune(r, ctx) {
                    Ok(Outcome::Removed) => {
                        r.insert("action".into(), json!("removed"));
                        r.insert("removed".into(), json!(true));
                    }
                    Ok(Outcome::Skipped(why)) => {
                        r.insert("action".into(), json!("skipped"));
                        r.insert("reason".into(), json!(why));
                        r.insert("removed".into(), json!(false));
                    }
                    Ok(Outcome::Failed(message)) | Err(message) => {
                        r.insert("action".into(), json!("remove_failed"));
                        r.insert("removed".into(), json!(false));
                        r.insert("error".into(), json!(if message.is_empty() { "remove_failed".to_string() } else { message }));
                    }
                }
            }
        }
    }
    let counts = compute_counts(&stores, errors.len());
    let mut report = Rec::new();
    report.insert("dry_run".into(), json!(!prune));
    report.insert("stores".into(), Value::Object(stores));
    report.insert("counts".into(), counts);
    report.insert("errors".into(), Value::Array(errors));
    report.insert("warnings".into(), Value::Array(warnings));
    report
}

/// 원본 `computeExitCode`.
fn exit_code(report: &Rec) -> u8 {
    let arr = |v: &Value, k: &str| v.get(k).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let whole = Value::Object(report.clone());
    if arr(&whole, "errors") > 0 {
        return 1;
    }
    let dry = report.get("dry_run") == Some(&Value::Bool(true));
    if !dry && report.get("counts").and_then(|c| c.get("failed")).and_then(Value::as_i64).unwrap_or(0) > 0 {
        return 1;
    }
    if report.get("empty_delete_receipts").is_some_and(|e| arr(e, "errors") > 0) {
        return 1;
    }
    if let Some(disk) = report.get("disk") {
        if arr(disk, "errors") > 0 {
            return 1;
        }
        if disk.get("dry_run") != Some(&Value::Bool(true)) && disk.get("totals").and_then(|t| t.get("failed")).and_then(Value::as_i64).unwrap_or(0) > 0 {
            return 1;
        }
    }
    0
}

/// 원본 `resolveGcAgentDir`(운영자 환경변수만; 프로젝트 `.env` 선언은 거르지 않는다 — `paths.rs` 머리말).
fn agent_dir_of(paths: &Paths) -> PathBuf {
    paths.agent_dir().to_path_buf()
}

pub fn run(_def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = match parse_args(argv) {
        Ok(p) => p,
        Err(message) => {
            usage_error(io, &message);
            return Ok(());
        }
    };
    if parsed.help {
        io.print(&help_text());
        return Ok(());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(message) => {
            io.eprint(&format!("{message}\n"));
            io.code = 1;
            return Ok(());
        }
    };
    let mut roots: Vec<String> = vec![];
    if parsed.empty_delete {
        match gc_empty::resolve_roots(&parsed.roots, &parsed.manifests) {
            Ok(r) => roots = r,
            Err(message) => {
                usage_error(io, &message);
                return Ok(());
            }
        }
    }
    let mut empty_report: Option<Value> = None;
    if parsed.empty_delete {
        // 발견은 읽기 전용이고 모든 루트를 먼저 훑은 뒤에야 빈 영수증 unlink나 일반 prune이 무엇이든 바꾼다.
        let (report, collected) = gc_empty::collect_for_gc(&roots);
        empty_report = Some(report);
        if parsed.prune && empty_report.as_ref().and_then(|r| r.get("errors")).and_then(Value::as_array).is_some_and(Vec::is_empty) {
            empty_report = Some(gc_empty::run(&roots, true, false, Some(&collected)));
        }
    }
    let ctx = Ctx { cwd: cwd.clone(), paths };
    // 명시한 빈 영수증 발견·정리가 실패하면 안전 관문이다: 일반 후보는 보고하되 그 실행의 파괴적 prune은 하지 않는다.
    let empty_errors = empty_report.as_ref().and_then(|r| r.get("errors")).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let ordinary_prune = parsed.prune && empty_errors == 0;
    let mut report = collect_report(&ctx, ordinary_prune);
    let operation = if parsed.repair { "repair_session_index" } else if parsed.prune { "prune" } else { "dry_run" };
    report.insert("operation".into(), json!(operation));
    let agent_dir = agent_dir_of(&ctx.paths);
    let index = gc_index::collect_health(parsed.repair, &agent_dir);
    report.insert("session_index".into(), Value::Object(index.clone()));
    if parsed.disk {
        report.insert("disk".into(), gc_disk::collect_report(&ctx, ordinary_prune));
    }
    if let Some(e) = empty_report {
        report.insert("empty_delete_receipts".into(), e);
    }
    if let Some(scope) = gc_stores::session_scope_usage(&ctx) {
        report.insert("session_scope".into(), scope);
    }
    let index_status = index.get("status").and_then(Value::as_str).unwrap_or("");
    let index_failed = matches!(index_status, "corrupt" | "unsupported" | "repair_failed");
    io.code = if index_failed { 1 } else { exit_code(&report) };
    if parsed.json {
        io.println(&super::config::js_json_pretty(&Value::Object(report)));
    } else {
        io.print(&build_text(&report));
        if let Some(disk) = report.get("disk") {
            io.print(&gc_disk::build_text(disk));
        }
    }
    Ok(())
}

// ───────────────────────────── 텍스트 ─────────────────────────────

fn heading(store: &str) -> &'static str {
    match store {
        "harness_leases" => "Harness owner leases",
        "file_locks" => "Config file-locks",
        "tmux_sessions" => "Tmux sessions",
        "registry_entries" => "Harness-root registry entries",
        "local_roots" => "Session local roots",
        "shell_snapshots" => "Shell snapshot roots",
        "sdk_snapshots" => "SDK snapshot spill roots",
        "python_runners" => "Python runner roots",
        _ => "Session local roots",
    }
}

fn action_label(r: &Rec) -> String {
    match s(r, "action").as_str() {
        "would_remove" => "would remove".into(),
        "removed" => "removed".into(),
        "remove_failed" => match r.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
            Some(e) => format!("remove failed: {e}"),
            None => "remove failed".into(),
        },
        "skipped" => format!("skipped: {}", s(r, "reason")),
        _ => "keep".into(),
    }
}

fn render_record(r: &Rec) -> String {
    let target = r.get("path").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| s(r, "id"));
    let pid = r.get("pid").map(|p| format!(" pid={}", pid_text(p))).unwrap_or_default();
    let pid_status = r.get("pid_status").and_then(Value::as_str).map(|p| format!(" ({p})")).unwrap_or_default();
    let note = r.get("detail").and_then(Value::as_str).filter(|d| !d.is_empty()).map(|d| format!(" — {d}")).unwrap_or_default();
    format!("  [{}] {target}{pid}{pid_status} :: {} — {}{note}", action_label(r), s(r, "status"), s(r, "reason"))
}

fn pid_text(v: &Value) -> String {
    match v {
        Value::Number(n) => n.as_f64().map(super::config::js_number).unwrap_or_default(),
        Value::String(t) => t.clone(),
        other => other.to_string(),
    }
}

/// 원본 `buildGcReportText`.
pub fn build_text(report: &Rec) -> String {
    let mut lines: Vec<String> = vec![];
    let dry = report.get("dry_run") == Some(&Value::Bool(true));
    if report.get("operation").and_then(Value::as_str) == Some("repair_session_index") {
        lines.push("gjc gc — session-index repair (other stores are report-only)".into());
    } else {
        lines.push(if dry { "gjc gc — dry run (no changes made; pass --prune to remove)" } else { "gjc gc — prune" }.into());
    }
    lines.push(String::new());
    for st in STORES {
        let records: Vec<&Rec> = report.get("stores").and_then(|s| s.get(st)).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_object).collect()).unwrap_or_default();
        lines.push(format!("{} ({})", heading(st), records.len()));
        if records.is_empty() {
            lines.push("  (none)".into());
        } else {
            lines.extend(records.iter().map(|r| render_record(r)));
        }
        lines.push(String::new());
    }
    if let Some(index) = report.get("session_index").and_then(Value::as_object) {
        let status = s(index, "status");
        let prefix = index.get("valid_prefix_seq").map(pid_text).unwrap_or_default();
        lines.push(format!("Session index: {status}; valid prefix sequence={prefix}"));
        if let Some(q) = index.get("quarantine_path").and_then(Value::as_str).filter(|q| !q.is_empty()) {
            lines.push(format!("  Quarantined suffix: {q}"));
        }
        if let Some(reason) = index.get("reason").and_then(Value::as_str).filter(|q| !q.is_empty()) {
            lines.push(format!("  {reason}"));
        }
        match status.as_str() {
            "corrupt" => lines.push("  Run `gjc gc --repair-session-index` to quarantine the corrupt suffix.".into()),
            "unsupported" => lines.push("  Upgrade GJC before attempting a repair; no index data was changed.".into()),
            "repaired" => lines.push("  Restart or re-register hosts whose only registration was in the quarantined suffix.".into()),
            _ => {}
        }
        lines.push(String::new());
    }
    if let Some(scope) = report.get("session_scope").and_then(Value::as_object) {
        let mib = |k: &str| format!("{:.1}", scope.get(k).and_then(Value::as_f64).unwrap_or(0.0) / (1024.0 * 1024.0));
        let headline = if s(scope, "status") == "over_limit" {
            "Session scope is OVER the managed budget — new sessions in this directory will fail to start"
        } else {
            "Session scope is approaching the managed budget"
        };
        lines.push(headline.into());
        let truncated = if scope.get("truncated") == Some(&Value::Bool(true)) { " (walk truncated; totals are a floor)" } else { "" };
        lines.push(format!("  {} MiB of {} MiB across {} entries{truncated}", mib("total_bytes"), mib("limit_bytes"), scope.get("entries").map(pid_text).unwrap_or_default()));
        lines.push(format!("  {}", s(scope, "path")));
        lines.push("  gc does not reclaim session records; move stale session directories out of the scope by hand.".into());
        lines.push(String::new());
    }
    if let Some(empty) = report.get("empty_delete_receipts") {
        lines.extend(gc_empty::text_lines(empty));
    }
    let warnings = report.get("warnings").and_then(Value::as_array).cloned().unwrap_or_default();
    if !warnings.is_empty() {
        lines.push(format!("Warnings ({})", warnings.len()));
        for w in warnings.iter().filter_map(Value::as_object) {
            lines.push(format!("  [{}/{}] {}", s(w, "store"), s(w, "scope"), s(w, "message")));
        }
        lines.push(String::new());
    }
    let errors = report.get("errors").and_then(Value::as_array).cloned().unwrap_or_default();
    if !errors.is_empty() {
        lines.push(format!("Errors ({})", errors.len()));
        for e in errors.iter().filter_map(Value::as_object) {
            lines.push(format!("  [{}/{}] {}", s(e, "store"), s(e, "scope"), s(e, "message")));
        }
        lines.push(String::new());
    }
    let c = report.get("counts").cloned().unwrap_or(Value::Null);
    let n = |k: &str| c.get(k).and_then(Value::as_i64).unwrap_or(0);
    let tail = if dry { format!("would_remove={}", n("would_remove")) } else { format!("removed={} failed={}", n("removed"), n("failed")) };
    lines.push(format!(
        "Summary: discovered={} stale={} alive={} eperm={} unknown={} terminal_lifecycle={} unclassified={} {tail} errors={} warnings={}",
        n("discovered"), n("stale"), n("alive"), n("eperm"), n("unknown"), n("terminal_lifecycle"), n("unclassified"), n("errors"), warnings.len()
    ));
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_headings_match_upstream_owned_temp_roots() {
        assert_eq!(
            STORES,
            [
                "harness_leases",
                "file_locks",
                "tmux_sessions",
                "registry_entries",
                "local_roots",
                "shell_snapshots",
                "sdk_snapshots",
                "python_runners",
            ]
        );
        assert_eq!(heading("shell_snapshots"), "Shell snapshot roots");
        assert_eq!(heading("sdk_snapshots"), "SDK snapshot spill roots");
        assert_eq!(heading("python_runners"), "Python runner roots");
        assert_eq!(
            gc_stores::adapters().into_iter().map(|a| a.store()).collect::<Vec<_>>(),
            STORES.to_vec()
        );
    }
}

//! `gjcn ralplan "<task>"`: 합의 계획 실행을 심는다(원본 `gjc-runtime/ralplan-runtime.ts`의 `handleConsensusHandoff`).
//!
//! - 모드 상태(`ralplan-state.json`, 단계 `planner`)를 영수증과 함께 적고, 진행 항목·스냅숏·HUD를 맞춘다.
//! - `--worktree-root <경로>`면 그 git 작업 트리 뿌리에 심는다(원본 #4693).
//! - 같은 세션을 다시 심으면 `run_id`와 저장소 바인딩을 이어받고, 바인딩이 지금 작업 트리와 어긋나면 거절한다.
//!
//! `--write`는 `ralplan_write.rs`가 맡고, `doctor`는 `gjc state doctor --skill ralplan`으로 넘긴다.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Map, Value, json};

use super::{CliOutcome, ReceiptSpec, Store, di_stage, now_iso, ralplan_write};

const SKILL: &str = "ralplan";
const BINDING_SCHEMA: &str = "gjc.repository_binding.v1";
/// 원본 `KNOWN_ARCHITECT_KINDS`·`KNOWN_CRITIC_KINDS`.
const KNOWN_KINDS: [&str; 1] = ["openai-code"];
/// 원본 `VALUE_FLAGS`: 값을 하나 받는 플래그(과제 문장에서 뺀다).
const VALUE_FLAGS: [&str; 20] = [
    "--stage",
    "--stage_n",
    "--artifact",
    "--artifact-env",
    "--run-id",
    "--session-id",
    "--architect",
    "--critic",
    "--planner-id",
    "--planner-resumable",
    "--architect-id",
    "--architect-resumable",
    "--critic-id",
    "--critic-resumable",
    "--fallback-reason",
    "--fallback-attempted-id",
    "--fallback-stage-n",
    "--fallback-receipt-path",
    "--lane-verdict",
    "--worktree-root",
];

/// 명령 실패: 원본 `RalplanCommandError`(종료 2)와 그 밖의 오류(세션 해석 등, 종료 1).
pub(super) struct Fail {
    pub(super) code: i32,
    pub(super) message: String,
}

pub(super) fn fail(code: i32, message: impl Into<String>) -> Fail {
    Fail { code, message: message.into() }
}

pub(super) type Res<T> = Result<T, Fail>;

/// 잠금 오류 같은 일반 오류(종료 1).
impl From<String> for Fail {
    fn from(message: String) -> Fail {
        fail(1, message)
    }
}

// ───────────────────────────── 인자 ─────────────────────────────

/// 원본 `flagValue`: 첫 플래그 바로 뒤 인자.
pub(super) fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).map(String::as_str)
}

pub(super) fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// 원본 `assertSafePathComponent`: `^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$`이고 `..`가 없어야 한다.
pub(super) fn assert_safe_component(value: &str, label: &str) -> Res<()> {
    let mut chars = value.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !first_ok || !rest_ok || value.len() > 64 || value.contains("..") {
        return Err(fail(2, format!("invalid path component for --{label}: {value}")));
    }
    Ok(())
}

/// 원본 `resolveGjcSessionForWrite`: 플래그 → `GJC_SESSION_ID`. 실패는 `SessionResolutionError`라 종료 1이다.
pub(super) fn resolve_session(args: &[String], env_session: Option<&str>) -> Res<String> {
    let checked = |id: &str| -> Res<String> {
        if id == "." || id == ".." || id.contains('/') || id.contains('\\') {
            return Err(fail(1, "session id must be a single path component (no separators or traversal)"));
        }
        Ok(id.to_string())
    };
    if let Some(flag) = flag_value(args, "--session-id") {
        let trimmed = flag.trim();
        if trimmed.is_empty() {
            return Err(fail(1, "--session-id was provided but blank; pass a non-empty session id or omit the flag"));
        }
        return checked(trimmed);
    }
    if let Some(e) = env_session.map(str::trim).filter(|s| !s.is_empty()) {
        return checked(e);
    }
    Err(fail(1, "a session id is required to write state: pass --session-id, payload session_id, or set GJC_SESSION_ID"))
}

/// 원본 `extractPositionalTask`: 값 플래그와 그 값, 알려진 스위치를 빼고 남은 말을 잇는다.
fn extract_task(args: &[String]) -> Res<String> {
    let mut parts: Vec<&str> = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if VALUE_FLAGS.contains(&arg.as_str()) {
            skip = true;
            continue;
        }
        if matches!(arg.as_str(), "--interactive" | "--deliberate" | "--write" | "--json") {
            continue;
        }
        if arg.starts_with('-') {
            return Err(fail(2, format!("unknown flag for gjc ralplan: {arg}")));
        }
        parts.push(arg);
    }
    Ok(parts.join(" ").trim().to_string())
}

/// 원본 `ConsensusHandoffArgs`.
struct Consensus {
    interactive: bool,
    deliberate: bool,
    architect: Option<String>,
    critic: Option<String>,
    session_id: String,
    task: String,
    json: bool,
}

fn known_kind(args: &[String], flag: &str) -> Res<Option<String>> {
    let kind = flag_value(args, flag).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(k) = kind.as_deref().filter(|k| !KNOWN_KINDS.contains(k)) {
        return Err(fail(2, format!("unknown {flag} kind: {k}. Expected one of: {}.", KNOWN_KINDS.join(", "))));
    }
    Ok(kind)
}

/// 원본 `resolveConsensusArgs`.
fn resolve_consensus(args: &[String], env_session: Option<&str>) -> Res<Consensus> {
    if has_flag(args, "--lane-verdict") {
        return Err(fail(2, "--lane-verdict is only supported with gjc ralplan --write."));
    }
    let architect = known_kind(args, "--architect")?;
    let critic = known_kind(args, "--critic")?;
    let session_id = resolve_session(args, env_session)?;
    assert_safe_component(&session_id, "session-id")?;
    let task = extract_task(args)?;
    Ok(Consensus { interactive: has_flag(args, "--interactive"), deliberate: has_flag(args, "--deliberate"), architect, critic, session_id, task, json: has_flag(args, "--json") })
}

// ───────────────────────────── 경로·git ─────────────────────────────

/// 노드 `path.resolve`처럼 `.`·`..`를 글자로만 정리한다.
pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn realpath_or_resolve(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| normalize(path))
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

/// git을 프로젝트 환경 변수 없이 돌린다(원본 `projectSafeSpawnEnv`). 성공했을 때만 표준 출력을 돌려준다.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end_matches(['\n', '\r']).to_string())
}

/// 원본 `repo.resolve`: 작업 트리 뿌리와 공용 git 디렉터리.
fn repo_resolve(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).filter(|s| !s.is_empty())?;
    let common = git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).filter(|s| !s.is_empty())?;
    Some((PathBuf::from(top), PathBuf::from(common)))
}

/// 원본 `captureRepositoryBinding`(+`publicRepositoryBinding`: 같은 키 순서).
pub(super) fn capture_binding(cwd: &Path, display_path: Option<&Path>) -> Map<String, Value> {
    let resolved = realpath_or_resolve(cwd);
    let repo = repo_resolve(&resolved);
    let mut b = Map::new();
    b.insert("schema".into(), json!(BINDING_SCHEMA));
    match &repo {
        Some((top, common)) => {
            b.insert("worktreeRoot".into(), json!(display(&realpath_or_resolve(top))));
            b.insert("commonDir".into(), json!(display(&realpath_or_resolve(common))));
        }
        None => {
            b.insert("worktreeRoot".into(), json!(display(&resolved)));
            b.insert("commonDir".into(), Value::Null);
        }
    }
    if let Some(d) = display_path {
        b.insert("displayPath".into(), json!(display(d)));
    }
    if repo.is_some() {
        if let Some(head) = git(&resolved, &["rev-parse", "--verify", "-q", "HEAD"]).filter(|s| !s.is_empty()) {
            b.insert("head".into(), json!(head));
        }
        if let Some(branch) = git(&resolved, &["symbolic-ref", "-q", "--short", "HEAD"]).filter(|s| !s.is_empty()) {
            b.insert("branch".into(), json!(branch));
        }
    }
    b
}

fn non_empty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `normalizeRelativeSubdir`.
fn normalize_relative_subdir(relative: &str) -> Result<String, String> {
    let mut s = relative.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.trim_start_matches('/').to_string();
    }
    let s = s.trim_end_matches('/').to_string();
    if s.is_empty() {
        return Err("relativeSubdir must be a non-empty relative path".into());
    }
    if s.starts_with('/') || s.split('/').any(|p| p == "..") {
        return Err("relativeSubdir must be repo-relative without '..' segments".into());
    }
    Ok(s)
}

/// 원본 `parseRepositoryBinding`(+`publicRepositoryBinding`).
pub(super) fn parse_binding(raw: &Value) -> Result<Map<String, Value>, String> {
    let Some(o) = raw.as_object() else { return Err("repository binding must be an object".into()) };
    if non_empty(o.get("schema")).as_deref() != Some(BINDING_SCHEMA) {
        return Err(format!("repository binding schema must be {BINDING_SCHEMA}"));
    }
    let pick = |a: &str, b: &str| o.get(a).filter(|v| !v.is_null()).or_else(|| o.get(b));
    let Some(root) = non_empty(pick("worktreeRoot", "worktree_root")) else { return Err("repository binding requires worktreeRoot".into()) };
    let common = match pick("commonDir", "common_dir") {
        None | Some(Value::Null) => None,
        Some(v) => Some(non_empty(Some(v)).ok_or("commonDir must be a string or null")?),
    };
    let relative = match pick("relativeSubdir", "relative_subdir") {
        None => None,
        Some(Value::String(s)) => Some(normalize_relative_subdir(s)?),
        Some(v) => Some(normalize_relative_subdir(&v.to_string())?),
    };
    let mut b = Map::new();
    b.insert("schema".into(), json!(BINDING_SCHEMA));
    b.insert("worktreeRoot".into(), json!(display(&normalize(Path::new(&root)))));
    b.insert("commonDir".into(), common.map_or(Value::Null, |c| json!(display(&normalize(Path::new(&c))))));
    if let Some(r) = relative {
        b.insert("relativeSubdir".into(), json!(r));
    }
    for (key, alt) in [("displayPath", "display_path"), ("head", "head"), ("branch", "branch")] {
        if let Some(v) = non_empty(pick(key, alt)) {
            b.insert(key.into(), json!(v));
        }
    }
    Ok(b)
}

fn binding_str<'a>(b: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    b.get(key).and_then(Value::as_str)
}

/// 원본 `repositoryBindingsMatch`: 둘 다 공용 디렉터리가 있으면 그것으로, 아니면 작업 트리 뿌리로 비교한다.
pub(super) fn bindings_match(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    match (binding_str(a, "commonDir"), binding_str(b, "commonDir")) {
        (Some(x), Some(y)) => normalize(Path::new(x)) == normalize(Path::new(y)),
        _ => binding_str(a, "worktreeRoot").map(|p| normalize(Path::new(p))) == binding_str(b, "worktreeRoot").map(|p| normalize(Path::new(p))),
    }
}

// ───────────────────────────── 대상 작업 트리 ─────────────────────────────

/// 원본 `resolveRalplanTargetRoot`: 저장 뿌리(물리 경로)와 `--worktree-root`로 골랐는지.
pub(super) fn resolve_target_root(args: &[String], cwd: &Path) -> Res<(PathBuf, bool)> {
    let occurrences: Vec<usize> = args.iter().enumerate().filter(|(_, a)| *a == "--worktree-root").map(|(i, _)| i).collect();
    let Some(&index) = occurrences.first() else { return Ok((realpath_or_resolve(cwd), false)) };
    if occurrences.len() > 1 {
        return Err(fail(2, "ralplan --worktree-root may be supplied at most once"));
    }
    let raw = args.get(index + 1).filter(|r| !r.starts_with('-')).map(|r| r.trim()).filter(|r| !r.is_empty());
    let Some(trimmed) = raw else { return Err(fail(2, "--worktree-root requires a non-empty path")) };
    let resolved = normalize(&cwd.join(trimmed));
    let canonical = fs::canonicalize(&resolved).map_err(|_| fail(2, format!("ralplan --worktree-root does not exist: {}", display(&resolved))))?;
    if !canonical.is_dir() {
        return Err(fail(2, format!("ralplan --worktree-root is not a directory: {}", display(&canonical))));
    }
    let Some((top, _)) = repo_resolve(&canonical) else {
        return Err(fail(2, format!("ralplan --worktree-root is not inside a git repository: {}", display(&canonical))));
    };
    let head = git(&canonical, &["rev-parse", "--verify", "HEAD"]).unwrap_or_default();
    let head = head.trim();
    if !(40..=64).contains(&head.len()) || !head.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(fail(2, format!("ralplan --worktree-root is not a valid git worktree: {}", display(&canonical))));
    }
    if git(&canonical, &["cat-file", "-t", head]).as_deref().map(str::trim) != Some("commit") {
        return Err(fail(2, format!("ralplan --worktree-root is not a commit worktree: {}", display(&canonical))));
    }
    let worktree_root = realpath_or_resolve(&top);
    if worktree_root != canonical {
        return Err(fail(2, format!("ralplan --worktree-root must be the git worktree root ({}), not a subdirectory: {}", display(&worktree_root), display(&canonical))));
    }
    Ok((canonical, true))
}

/// 원본 `assertExplicitTargetGjcNotSymlinked`.
pub(super) fn assert_gjc_not_symlinked(root: &Path) -> Res<()> {
    let gjc = root.join(".gjc");
    let meta = match fs::symlink_metadata(&gjc) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(fail(2, format!("failed to inspect {}: {e}", display(&gjc)))),
    };
    if meta.file_type().is_symlink() {
        return Err(fail(2, format!("ralplan --worktree-root refuses a symlinked .gjc root: {}", display(&gjc))));
    }
    let (real_gjc, real_root) = (realpath_or_resolve(&gjc), realpath_or_resolve(root));
    if !real_gjc.starts_with(&real_root) {
        return Err(fail(2, format!("ralplan --worktree-root .gjc escapes the target worktree: {}", display(&gjc))));
    }
    Ok(())
}

// ───────────────────────────── 심기 ─────────────────────────────

/// 원본 `readExistingStateForMutation`의 결과.
pub(super) enum Existing {
    Absent,
    Valid(Map<String, Value>),
    Corrupt(String),
}

pub(super) fn read_existing(path: &Path) -> Existing {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Existing::Absent,
        Err(e) => return Existing::Corrupt(e.to_string()),
    };
    match di_stage::parse_js_json(&text) {
        Ok(Value::Object(m)) => Existing::Valid(m),
        Ok(_) => Existing::Corrupt("state file must contain a JSON object".into()),
        Err(e) => Existing::Corrupt(e),
    }
}

/// 원본 `enforceRalplanRepositoryBinding`: 실행 상태의 저장소 바인딩을 읽어 지금 작업 트리와 어긋나면 거절한다.
pub(super) fn enforce_binding(root: &Path, session_id: &str, exact: bool) -> Res<Map<String, Value>> {
    let state_path = Store::new(root, session_id).mode_path(SKILL);
    let existing = match read_existing(&state_path) {
        Existing::Corrupt(e) => return Err(fail(2, format!("existing ralplan state is corrupt or tampered ({e}); refusing to proceed at {}", display(&state_path)))),
        Existing::Absent if exact => {
            return Err(fail(2, format!("ralplan --worktree-root {} holds no seeded ralplan run state for session {session_id}; seed the run at the target worktree first, or pass the seeded run's repository_binding.worktreeRoot", display(root))));
        }
        Existing::Absent => return Ok(capture_binding(root, Some(root))),
        Existing::Valid(m) => m,
    };
    let state_path = state_path.as_path();
    let Some(raw) = existing.get("repository_binding").or_else(|| existing.get("repositoryBinding")) else {
        if exact {
            return Err(fail(2, format!("ralplan run state at {} predates repository binding; re-seed the run at the target worktree", display(state_path))));
        }
        return Ok(capture_binding(root, Some(root)));
    };
    let rejected = |m: String| fail(2, format!("ralplan repository binding rejected: {m}"));
    let binding = parse_binding(raw).map_err(rejected)?;
    let active = capture_binding(root, None);
    if exact {
        let (target, bound) = (binding_str(&active, "worktreeRoot").unwrap_or(""), binding_str(&binding, "worktreeRoot").unwrap_or(""));
        if normalize(Path::new(target)) != normalize(Path::new(bound)) {
            return Err(rejected(format!("ralplan explicit target worktree must exactly equal the run's bound worktreeRoot (linked worktrees sharing one commonDir are not accepted in --worktree-root mode). target={target} bound={bound}")));
        }
        return Ok(binding);
    }
    if !bindings_match(&active, &binding) {
        let common = |b: &Map<String, Value>| binding_str(b, "commonDir").unwrap_or("none").to_string();
        return Err(rejected(format!(
            "Active worktree does not match plan/task repository binding. A task cannot authorize a foreign repository by changing tasks[].repositoryBinding; start a new session in the approved worktree (for example, gjc --cwd <approved-worktree>) to establish task authority. active={} (commonDir={}) bound={} (commonDir={}).",
            binding_str(&active, "worktreeRoot").unwrap_or(""),
            common(&active),
            binding_str(&binding, "worktreeRoot").unwrap_or(""),
            common(&binding)
        )));
    }
    Ok(binding)
}

/// 원본 `seedRalplanState`: `(상태 경로, run_id, 저장소 바인딩)`.
fn seed_state(store: &Store, c: &Consensus, explicit: bool) -> Res<(PathBuf, String, Map<String, Value>)> {
    let path = store.mode_path(SKILL);
    let _lock = super::state_lock::hold(&path)?;
    let existing = match read_existing(&path) {
        Existing::Corrupt(e) => return Err(fail(2, format!("existing ralplan state is corrupt or tampered ({e}); refusing to overwrite {}", display(&path)))),
        Existing::Absent => None,
        Existing::Valid(m) => Some(m),
    };
    let existing_run = existing.as_ref().and_then(|m| m.get("run_id")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let run_id = existing_run.clone().unwrap_or_else(|| c.session_id.clone());
    assert_safe_component(&run_id, "run-id")?;
    let now = now_iso();
    let binding = match (&existing_run, &existing) {
        (Some(_), Some(_)) => enforce_binding(&store.cwd, &c.session_id, explicit)?,
        _ => capture_binding(&store.cwd, Some(&store.cwd)),
    };
    let mut s = Map::new();
    s.insert("active".into(), json!(true));
    s.insert("current_phase".into(), json!("planner"));
    s.insert("skill".into(), json!(SKILL));
    s.insert("version".into(), json!(2));
    s.insert("mode".into(), json!(if c.deliberate { "deliberate" } else { "short" }));
    s.insert("interactive".into(), json!(c.interactive));
    s.insert("task".into(), json!(c.task));
    s.insert("run_id".into(), json!(run_id));
    s.insert("updated_at".into(), json!(now));
    s.insert("repository_binding".into(), Value::Object(binding.clone()));
    if let Some(prev) = existing.as_ref().filter(|m| m.get("active") == Some(&Value::Bool(true))) {
        for field in ["handoff_from", "handoff_at"] {
            if let Some(v) = prev.get(field).filter(|v| v.is_string()) {
                s.insert(field.into(), v.clone());
            }
        }
    }
    if let Some(k) = &c.architect {
        s.insert("architect_kind".into(), json!(k));
    }
    if let Some(k) = &c.critic {
        s.insert("critic_kind".into(), json!(k));
    }
    s.insert("session_id".into(), json!(c.session_id));
    let mutated = now_iso();
    let mutation_id = format!("{SKILL}:{mutated}");
    let spec = ReceiptSpec { owner: "gjc-runtime", command: "gjc ralplan seed", mutation_id: &mutation_id, now: &mutated, forced: None };
    store.write_mode(SKILL, s, &spec).map_err(|e| fail(1, e))?;
    store.audit(Some(SKILL), "write", "gjc-runtime", false, std::slice::from_ref(&path));
    touch_activity(store, &path);
    Ok((path, run_id, binding))
}

/// 원본 `writeSessionActivityMarker`(작성자 `ralplan-runtime`).
pub(super) fn touch_activity(store: &Store, path: &Path) {
    let marker = json!({"session_id": store.session_id, "updated_at": now_iso(), "writer": "ralplan-runtime", "path": display(path)});
    if let Some(dir) = store.state_dir().parent() {
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(dir.join(".session-activity.json"), format!("{}\n", serde_json::to_string_pretty(&marker).unwrap_or_default()));
    }
}

/// 원본 `handleConsensusHandoff`.
fn handle_seed(args: &[String], cwd: &Path, env_session: Option<&str>) -> Res<String> {
    let (root, explicit) = resolve_target_root(args, cwd)?;
    if explicit {
        assert_gjc_not_symlinked(&root)?;
    }
    let c = resolve_consensus(args, env_session)?;
    if c.task.is_empty() {
        return Err(fail(2, "gjc ralplan requires a task description, e.g. `gjc ralplan \"<task>\"`."));
    }
    let store = Store::new(&root, &c.session_id);
    let (state_path, run_id, binding) = seed_state(&store, &c, explicit)?;
    let mode = if c.deliberate { "deliberate" } else { "short" };
    let summary = format!("{mode} run · {}", if c.interactive { "interactive" } else { "automated" });
    ralplan_write::sync_hud(&store, &ralplan_write::HudSync { stage: "planner", pending_approval: false, iteration: Some(1), run_id: Some(&run_id), review_pass_budget: None, summary });
    if c.json {
        let receipt = json!({"ok": true, "session_id": c.session_id, "skill": SKILL, "mode": mode, "state_path": display(&state_path), "run_id": run_id, "handoff": "/skill:ralplan", "repository_binding": binding});
        return Ok(format!("{receipt}\n"));
    }
    Ok(format!(
        "ralplan seed run_id={run_id}\nstate_path={}\nmode={mode} interactive={} architect={} critic={}\nhandoff=/skill:ralplan\n",
        display(&state_path),
        c.interactive,
        c.architect.as_deref().unwrap_or("default"),
        c.critic.as_deref().unwrap_or("default")
    ))
}

/// `gjcn ralplan …` 진입점(원본 `runNativeRalplanCommand`).
pub fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    // 원본 `handleDoctor`: `gjc state doctor --skill ralplan …`과 같다.
    if args.first().map(String::as_str) == Some("doctor") {
        let mut forwarded = vec!["doctor".to_string(), "--skill".into(), SKILL.into()];
        forwarded.extend(args[1..].iter().cloned());
        return super::run_cli(&forwarded, cwd, &super::new_session_id());
    }
    if has_flag(args, "--write") {
        return ralplan_write::run(args, cwd, env_session);
    }
    match handle_seed(args, cwd, env_session) {
        Ok(stdout) => CliOutcome::ok(stdout),
        Err(f) => CliOutcome::fail_with(f.code, f.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 과제는_값_플래그와_스위치를_빼고_잇는다() {
        assert_eq!(extract_task(&argv(&["--json", "작업", "--critic", "openai-code", "하나"])).ok().as_deref(), Some("작업 하나"));
        assert_eq!(extract_task(&argv(&["작업", "--bogus"])).err().map(|f| f.message).as_deref(), Some("unknown flag for gjc ralplan: --bogus"));
    }

    #[test]
    fn 경로_구성요소_검사는_원본_정규식과_같다() {
        assert!(assert_safe_component("sess-1", "run-id").is_ok());
        assert!(assert_safe_component("a.b", "run-id").is_ok());
        for bad in [".a", "a..b", "a/b", "", "가"] {
            assert!(assert_safe_component(bad, "run-id").is_err(), "{bad}");
        }
        assert!(assert_safe_component(&"a".repeat(65), "run-id").is_err());
    }

    #[test]
    fn 심기는_상태_항목_스냅숏을_적고_다시_심으면_run_id를_잇는다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let out = run(&argv(&["--json", "--deliberate", "작업"]), &cwd, Some("s1"));
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["mode"], "deliberate");
        assert_eq!(v["run_id"], "s1");
        let store = Store::new(&cwd, "s1");
        let state = store.read_mode(SKILL).unwrap();
        assert_eq!(state["current_phase"], "planner");
        assert!(state.get("state_revision").is_none());
        assert_eq!(state["receipt"]["command"], "gjc ralplan seed");
        let snap = store.snapshot().unwrap();
        assert_eq!(snap["active_skills"][0]["hud"]["summary"], "deliberate run · automated");
        // run_id를 바꿔 두면 다시 심어도 이어받는다.
        let mut m = state.as_object().unwrap().clone();
        m.insert("run_id".into(), json!("keep-me"));
        fs::write(store.mode_path(SKILL), serde_json::to_string(&Value::Object(m)).unwrap()).unwrap();
        let again = run(&argv(&["둘째"]), &cwd, Some("s1"));
        assert_eq!(again.code, 0, "{}", again.stderr);
        assert!(again.stdout.starts_with("ralplan seed run_id=keep-me\n"));
        assert_eq!(store.snapshot().unwrap()["state_revision"], 2);
    }

    #[test]
    fn 바인딩이_다른_작업_트리면_다시_심기를_거절한다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        assert_eq!(run(&argv(&["작업"]), &cwd, Some("s1")).code, 0);
        let store = Store::new(&cwd, "s1");
        let mut m = store.read_mode(SKILL).unwrap().as_object().unwrap().clone();
        m.insert("repository_binding".into(), json!({"schema": BINDING_SCHEMA, "worktreeRoot": "/nowhere", "commonDir": null}));
        fs::write(store.mode_path(SKILL), serde_json::to_string(&Value::Object(m)).unwrap()).unwrap();
        let out = run(&argv(&["작업"]), &cwd, Some("s1"));
        assert_eq!(out.code, 2);
        assert!(out.stderr.starts_with("ralplan repository binding rejected: Active worktree does not match"), "{}", out.stderr);
    }

    #[test]
    fn 세션과_과제가_없으면_원본_종료코드로_실패한다() {
        let t = tempfile::tempdir().unwrap();
        let none = run(&argv(&["작업"]), t.path(), None);
        assert_eq!((none.code, none.stderr.as_str()), (1, "a session id is required to write state: pass --session-id, payload session_id, or set GJC_SESSION_ID"));
        assert_eq!(run(&argv(&["--json"]), t.path(), Some("s1")).code, 2);
        let arch = run(&argv(&["--architect", "x", "작업"]), t.path(), Some("s1"));
        assert_eq!(arch.stderr, "unknown --architect kind: x. Expected one of: openai-code.");
    }
}

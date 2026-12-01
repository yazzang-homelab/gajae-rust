//! 정식 상태 계층. 원본 `question-state.ts` 449-470(경로)·1302-1323(`initializeCoordinatorNamespace`), `policy.ts` 354-356(projection 경로),
//! `server.ts` 6111-6124(`registeredSessionIds`). S1은 비어 있는 정식 네임스페이스만 다룬다(비어 있지 않으면 호출부가 거절한다).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use gjc_sdk_state::durability::{ensure_dir, write_atomic};
use gjc_sdk_state::file_lock::{FileLockOptions, with_file_lock};
use serde_json::{Value, json};

use crate::errors::Failure;
use crate::policy::Config;
use crate::util::{path_join, valid_session_id};

/// 원본 `CoordinatorStatePaths` 중 S1이 쓰는 것.
#[derive(Debug, Clone)]
pub struct StatePaths {
    pub root: PathBuf,
    pub registry: PathBuf,
    pub registry_lock: PathBuf,
    pub sessions: PathBuf,
    pub journal: PathBuf,
    /// `policy.ts` `coordinatorNamespacePath`: `<root>/projections`.
    pub projections: PathBuf,
    /// 이름만 바뀐 이전 형식 디렉터리(`<stateRoot>/<profile>/<repo>`). 이주 입력일 뿐 권위가 아니다.
    pub legacy: PathBuf,
}

pub fn state_paths(config: &Config) -> StatePaths {
    let root = config.state_root.join("v1").join(&config.namespace.identity);
    StatePaths {
        registry: root.join("namespace-registry.v1.json"),
        registry_lock: root.join("namespace-registry.lock"),
        sessions: root.join("sessions"),
        journal: root.join("projections").join("events").join("event-journal.jsonl"),
        projections: root.join("projections"),
        legacy: path_join(
            &config.state_root,
            &[config.namespace.profile.as_deref().unwrap_or("unscoped-profile"), config.namespace.repo.as_deref().unwrap_or("unscoped-repo")],
        ),
        root,
    }
}

fn state_failure(error: impl std::fmt::Display) -> Failure {
    Failure::message(error.to_string())
}

/// 원본 `initializeCoordinatorNamespace`: 0700 디렉터리를 만들고, 잠금 안에서 레지스트리가 없으면 초기 레지스트리를 원자적으로 쓴다.
/// 있는데 `schema_version`·`namespace_id`가 다르거나 JSON이 깨졌으면 `state_corrupt`.
pub fn initialize_namespace(paths: &StatePaths) -> Result<(), Failure> {
    ensure_dir(&paths.root).map_err(state_failure)?;
    ensure_dir(&paths.sessions).map_err(state_failure)?;
    // 정식 쪽 `events/`는 비어 있는 채로 만들어진다. 저널은 `projections/events/`에 있다(실측).
    ensure_dir(&paths.root.join("events")).map_err(state_failure)?;
    let namespace_id = paths.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    with_file_lock(&paths.registry_lock, &FileLockOptions::default(), || -> Result<(), Failure> {
        match read_registry(&paths.registry)? {
            None => {
                let initial = json!({
                    "schema_version": 1,
                    "namespace_id": namespace_id,
                    "creations": {},
                    "deletions": {},
                    "roster": {},
                    "scheduler_revision": 0,
                    "scheduler_cursor": "",
                    "retained_sessions": {},
                    "delivery_discovery_cursor": "@session:",
                });
                write_atomic(&paths.registry, &initial.to_string()).map_err(state_failure)
            }
            Some(existing) => {
                if existing.get("schema_version") == Some(&json!(1)) && existing.get("namespace_id") == Some(&json!(namespace_id)) {
                    Ok(())
                } else {
                    Err(Failure::message("state_corrupt"))
                }
            }
        }
    })
    .map_err(state_failure)?
}

/// 원본 `readJson`: 없으면 `None`, JSON이 깨졌으면 `state_corrupt`, 그 밖의 읽기 오류는 그대로.
fn read_registry(file: &Path) -> Result<Option<Value>, Failure> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| Failure::message("state_corrupt")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(state_failure(e)),
    }
}

fn entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
}

fn filled(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    }
}

/// S1이 다루지 못하는 비어 있지 않은 정식 네임스페이스의 이유(없으면 빈 네임스페이스). 계획 §4 S1의 다섯 조건을 이 순서로 본다.
pub fn nonempty_reason(paths: &StatePaths) -> Option<&'static str> {
    if let Ok(Some(registry)) = read_registry(&paths.registry) {
        for key in ["roster", "creations", "deletions", "retained_sessions"] {
            if filled(registry.get(key)) {
                return Some(match key {
                    "roster" => "namespace registry roster",
                    "creations" => "namespace registry creations",
                    "deletions" => "namespace registry deletions",
                    _ => "namespace registry retained sessions",
                });
            }
        }
    }
    if entries(&paths.sessions).iter().any(|name| valid_session_id(name)) {
        return Some("canonical session state");
    }
    if entries(&paths.projections.join("sessions")).iter().any(|name| name.ends_with(".json")) {
        return Some("session projections");
    }
    if !entries(&paths.projections.join("codex-handoffs")).is_empty() {
        return Some("codex handoff projections");
    }
    if !entries(&paths.legacy.join("sessions")).is_empty() {
        return Some("legacy namespace sessions");
    }
    None
}

/// 원본 `registeredSessionIds`: projection 파일이 있고 `cwd`가 문자열인 세션 id.
pub fn registered_session_ids(paths: &StatePaths) -> BTreeSet<String> {
    let directory = paths.projections.join("sessions");
    let mut registered = BTreeSet::new();
    for name in entries(&directory) {
        let Some(session_id) = name.strip_suffix(".json") else { continue };
        if !valid_session_id(session_id) || !directory.join(&name).is_file() {
            continue;
        }
        let record = fs::read(directory.join(&name)).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if record.as_ref().and_then(|r| r.get("cwd")).is_some_and(Value::is_string) {
            registered.insert(session_id.to_string());
        }
    }
    registered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::MutationClass;
    use crate::policy::Namespace;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;

    fn config(state: &Path) -> Config {
        Config {
            allowed_roots: vec![],
            mutation_classes: HashSet::<MutationClass>::new(),
            artifact_byte_cap: 65536,
            namespace: Namespace { profile: Some("cmp".into()), repo: Some("cmp".into()), identity: "ns1_c85704db8ebe8aa3011906c6b15bddc1".into() },
            state_root: state.to_path_buf(),
            session_command: None,
            managed_worktree_roots: vec![], require_worktree: false, force_stop_enabled: false, session_idle_ttl_ms: 1_800_000, session_sweep_interval_ms: 300_000,
        }
    }

    #[test]
    fn initialize_creates_original_tree_and_registry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state_paths(&config(dir.path()));
        initialize_namespace(&paths).unwrap();
        initialize_namespace(&paths).unwrap();
        let text = fs::read_to_string(&paths.registry).unwrap();
        assert_eq!(text.len(), 224, "원본 실측: 한 줄 224바이트");
        assert!(!text.contains('\n'));
        assert_eq!(fs::metadata(&paths.registry).unwrap().permissions().mode() & 0o777, 0o600);
        for dir in [&paths.root, &paths.sessions, &paths.root.join("events")] {
            assert_eq!(fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert!(!paths.registry_lock.exists());
        assert_eq!(nonempty_reason(&paths), None);
    }

    #[test]
    fn corrupt_registry_is_state_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state_paths(&config(dir.path()));
        initialize_namespace(&paths).unwrap();
        fs::write(&paths.registry, "{").unwrap();
        assert_eq!(initialize_namespace(&paths), Err(Failure::message("state_corrupt")));
        fs::write(&paths.registry, r#"{"schema_version":1,"namespace_id":"other"}"#).unwrap();
        assert_eq!(initialize_namespace(&paths), Err(Failure::message("state_corrupt")));
    }

    #[test]
    fn five_nonempty_conditions_are_detected() {
        type Case<'a> = (&'a str, Box<dyn Fn(&StatePaths)>);
        let cases: Vec<Case> = vec![
            ("registry", Box::new(|p| {
                let mut r: Value = serde_json::from_str(&fs::read_to_string(&p.registry).unwrap()).unwrap();
                r["retained_sessions"] = json!({"a": {}});
                fs::write(&p.registry, r.to_string()).unwrap();
            })),
            ("sessions", Box::new(|p| fs::create_dir(p.sessions.join("abc")).unwrap())),
            ("projection", Box::new(|p| {
                fs::create_dir_all(p.projections.join("sessions")).unwrap();
                fs::write(p.projections.join("sessions/abc.json"), "{}").unwrap();
            })),
            ("handoff", Box::new(|p| {
                fs::create_dir_all(p.projections.join("codex-handoffs")).unwrap();
                fs::write(p.projections.join("codex-handoffs/x"), "").unwrap();
            })),
            ("legacy", Box::new(|p| {
                fs::create_dir_all(p.legacy.join("sessions")).unwrap();
                fs::write(p.legacy.join("sessions/x.json"), "{}").unwrap();
            })),
        ];
        for (label, mutate) in cases {
            let dir = tempfile::tempdir().unwrap();
            let paths = state_paths(&config(dir.path()));
            initialize_namespace(&paths).unwrap();
            mutate(&paths);
            assert!(nonempty_reason(&paths).is_some(), "{label}");
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = state_paths(&config(dir.path()));
        initialize_namespace(&paths).unwrap();
        fs::create_dir(paths.sessions.join(".bad")).unwrap();
        assert_eq!(nonempty_reason(&paths), None, "id 패턴에 안 맞는 항목은 세지 않는다");
        assert!(paths.legacy.ends_with("cmp/cmp"));
    }

    #[test]
    fn registered_ids_need_string_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let paths = state_paths(&config(dir.path()));
        let sessions = paths.projections.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(sessions.join("a.json"), r#"{"cwd":"/x"}"#).unwrap();
        fs::write(sessions.join("b.json"), r#"{"cwd":5}"#).unwrap();
        fs::write(sessions.join("c.json"), "{").unwrap();
        fs::write(sessions.join("..d.json"), r#"{"cwd":"/x"}"#).unwrap();
        assert_eq!(registered_session_ids(&paths).into_iter().collect::<Vec<_>>(), vec!["a".to_string()]);
    }
}

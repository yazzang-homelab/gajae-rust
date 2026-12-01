//! `gjc doctor` 점검 수집기. 원본 `cli/doctor/checks.ts`(runtime·config·permissions·installation·link·credentials·mcp)와
//! `service-targets.ts`(서비스 산출물)·`plugin-targets.ts`(플러그인 등록부 목록, 읽기 전용).
//!
//! 수집기마다 `Vec<Value>`(점검 JSON)를 돌려준다. 보수 계획용 대상 표(원본 `context.targets`)는 보수를 옮기지 않아 두지 않는다.

use super::doctor_args::Options;
use super::doctor_core::{DOCTOR_FILE_LIMIT, Observation, Root, canonical_digest, check, evidence, io_errno, mapping, read_file, resolve_root};
use super::mcp_store::compute_autoload_status;
use gjc_session::Paths;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

/// 원본 `DoctorConfigSource`.
#[derive(Clone)]
pub struct Source {
    pub scope: &'static str,
    pub root: Root,
    pub config_path: PathBuf,
    pub mcp_path: PathBuf,
}

pub struct Context {
    pub options: Options,
    pub cwd: PathBuf,
    pub paths: Paths,
    pub agent_root: Root,
    pub install_root: Root,
    pub sources: Vec<Source>,
    pub executable: PathBuf,
}

/// 원본 `createDoctorContext`.
pub fn create_context(options: Options, paths: Paths, cwd: &Path) -> Context {
    let cwd = lexical(cwd);
    let user_root = resolve_root("config-user", paths.agent_dir());
    let project_dir = Paths::project_agent_dir(&cwd);
    let project_root = resolve_root("config-project", &project_dir);
    let mut sources = vec![
        Source { scope: "user", config_path: PathBuf::from(&user_root.locator).join("config.yml"), mcp_path: paths.agent_dir().join("mcp.json"), root: user_root },
        Source { scope: "project", config_path: PathBuf::from(&project_root.locator).join("config.yml"), mcp_path: project_dir.join("mcp.json"), root: project_root },
    ];
    if let Some(scope) = &options.scope {
        sources.retain(|s| s.scope == scope);
    }
    // 원본의 "compiled" 설치와 같이 실행 파일이 곧 설치 항목, 설치 폴더는 그 부모.
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("gjcn"));
    let install_dir = executable.parent().map(Path::to_path_buf).unwrap_or_default();
    let agent_root = resolve_root("agent", paths.agent_dir());
    let install_root = resolve_root("install", &install_dir);
    Context { options, cwd, paths, agent_root, install_root, sources, executable }
}

fn lexical(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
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

fn s(v: &str) -> Value {
    json!(v)
}

fn target_config(root_id: &str, scope: &str, key: &str) -> String {
    format!("t1:config:{root_id}:{scope}:{key}")
}

/// 원본 `fileCheck`: 읽기 성공이 아니면 점검 결과, 성공이면 `None`.
fn file_check(id: &str, target_id: &str, obs: &Observation, source: &Source) -> Option<Value> {
    if !source.root.resolved {
        return Some(check(
            id,
            target_id,
            vec![("scope", s(source.scope)), ("execution", s("blocked")), ("health", s("unknown")), ("evidenceLevel", s("observed")), ("reasonCode", s("root_resolution_unknown"))],
        ));
    }
    if matches!(obs, Observation::Read { .. }) {
        return None;
    }
    let missing = obs.status() == "missing";
    Some(check(
        id,
        target_id,
        vec![
            ("scope", s(source.scope)),
            ("execution", s(if missing { "completed" } else { "blocked" })),
            ("health", s(if missing { "not_applicable" } else { "unknown" })),
            ("evidenceLevel", s("observed")),
            ("reasonCode", json!(format!("file_{}", obs.status()))),
            ("evidence", match obs.errno() {
                Some(e) => evidence(vec![("errno", s(e))]),
                None => json!({}),
            }),
        ],
    ))
}

/// 원본 `parseConfig`: 실패 이유 코드 또는 최상위 매핑.
fn parse_config(obs: &Observation, yaml: bool) -> (Option<Map<String, Value>>, Option<&'static str>) {
    let Observation::Read { text, .. } = obs else { return (None, None) };
    let parsed: Result<Value, ()> = if yaml {
        if text.trim().is_empty() || text.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with('#')) {
            Ok(Value::Null)
        } else {
            serde_yaml_ng::from_str::<Value>(text).map_err(|_| ())
        }
    } else {
        let stripped = strip_jsonc(text);
        if stripped.trim().is_empty() { Err(()) } else { serde_json::from_str::<Value>(&stripped).map_err(|_| ()) }
    };
    match parsed {
        Ok(Value::Object(m)) => (Some(m), None),
        Ok(_) => (None, Some("config_root_not_mapping")),
        // 파서 오류에는 자격 증명이 든 소스 조각이 있을 수 있어 이유 코드만 남긴다.
        Err(()) => (None, Some("config_parse_error")),
    }
}

/// Bun `JSONC.parse`: 주석과 꼬리 쉼표를 허용한다(주석을 먼저 걷은 뒤 꼬리 쉼표를 지운다).
fn strip_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut plain = String::new();
    let mut i = 0;
    let mut in_str = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            plain.push(c);
            if c == '\\' && i + 1 < chars.len() {
                plain.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            i += 1;
        } else if c == '"' {
            in_str = true;
            plain.push(c);
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else {
            plain.push(c);
            i += 1;
        }
    }
    let chars: Vec<char> = plain.chars().collect();
    let mut out = String::new();
    let mut in_str = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if !matches!(chars.get(j), Some(']' | '}')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// 원본 `collectRuntime`. `runtimeVersion`은 JS 런타임(Bun) 버전 자리라 이 구현의 네이티브 런타임 이름을 쓴다.
pub fn collect_runtime(ctx: &Context) -> Vec<Value> {
    vec![check(
        "runtime.identity",
        &format!("t1:runtime:{}", ctx.install_root.root_id),
        vec![
            ("execution", s("completed")),
            ("health", s("ok")),
            ("evidenceLevel", s("observed")),
            ("reasonCode", s("runtime_available")),
            ("evidence", evidence(vec![("version", s(crate::VERSION)), ("runtimeVersion", s("rust-native")), ("platform", s("linux")), ("arch", s(arch())), ("channel", s("standalone"))])),
        ],
    )]
}

/// Node `process.arch`.
fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

pub fn collect_config(ctx: &Context) -> Vec<Value> {
    let mut checks = Vec::new();
    for idx in 0..ctx.sources.len() {
        let source = ctx.sources[idx].clone();
        let obs = read_file(&source.config_path, DOCTOR_FILE_LIMIT);
        let (document, parse_reason) = parse_config(&obs, true);
        let skills_value = document.as_ref().and_then(|d| d.get("skills"));
        let skills = mapping(skills_value);
        for schema_key in ["skills.enabled", "skills.enableSkillCommands"] {
            let field = &schema_key["skills.".len()..];
            let before = skills.and_then(|m| m.get(field)).cloned();
            let target_id = target_config(&source.root.root_id, source.scope, schema_key);
            let id = format!("config.{}.{schema_key}", source.scope);
            if let Some(failure) = file_check(&id, &target_id, &obs, &source) {
                checks.push(failure);
                continue;
            }
            let reason = parse_reason.unwrap_or_else(|| {
                if skills_value.is_some() && skills.is_none() {
                    "config_skills_not_mapping"
                } else if before.as_ref().is_some_and(|b| !b.is_boolean()) {
                    "config_invalid_boolean"
                } else {
                    "config_field_valid"
                }
            });
            let mut ev = vec![("schemaLocation", s(schema_key)), ("present", json!(before.is_some()))];
            if let Some(Value::Bool(b)) = &before {
                ev.push(("enabled", json!(b)));
            }
            ev.push(("schemaCoverage", s("selected_fields")));
            checks.push(check(
                &id,
                &target_id,
                vec![
                    ("scope", s(source.scope)),
                    ("execution", s("completed")),
                    ("health", s(if reason == "config_field_valid" { "ok" } else { "error" })),
                    ("evidenceLevel", s("observed")),
                    ("reasonCode", s(reason)),
                    ("evidence", evidence(ev)),
                    ("remediationIds", json!(["config.set-validated"])),
                ],
            ));
        }
    }
    checks
}

pub fn collect_permissions(ctx: &Context) -> Vec<Value> {
    let Some(idx) = ctx.sources.iter().position(|s| s.scope == "user") else { return vec![] };
    let source = ctx.sources[idx].clone();
    let obs = read_file(&source.config_path, DOCTOR_FILE_LIMIT);
    let target_id = format!("t1:permission:{}:user:config-yml", source.root.root_id);
    if let Some(failure) = file_check("permissions.user.config", &target_id, &obs, &source) {
        return vec![failure];
    }
    let Observation::Read { mode, owner, .. } = &obs else { return vec![] };
    let exposed = mode & 0o077 != 0;
    // SAFETY: getuid는 실패하지 않는다.
    let uid = unsafe { libc::getuid() };
    vec![check(
        "permissions.user.config",
        &target_id,
        vec![
            ("scope", s("user")),
            ("execution", s("completed")),
            ("health", s(if exposed { "warning" } else { "ok" })),
            ("evidenceLevel", s("observed")),
            ("reasonCode", s(if exposed { "mode_exposes_config" } else { "mode_private" })),
            ("evidence", evidence(vec![("mode", json!(mode & 0o777)), ("ownerMatches", json!(*owner == uid)), ("aclCoverage", s("not_probed"))])),
            ("remediationIds", json!(["permissions.restrict-owned-config"])),
        ],
    )]
}

pub fn collect_mcp(ctx: &Context) -> Vec<Value> {
    let mut checks = Vec::new();
    for idx in 0..ctx.sources.len() {
        let source = ctx.sources[idx].clone();
        let obs = read_file(&source.mcp_path, DOCTOR_FILE_LIMIT);
        let id = format!("mcp.{}.configuration", source.scope);
        let root_target = format!("t1:mcp-config:{}:{}", source.root.root_id, source.scope);
        if let Some(failure) = file_check(&id, &root_target, &obs, &source) {
            checks.push(failure);
            continue;
        }
        let json_file = source.mcp_path.to_string_lossy().ends_with(".json");
        let (document, parse_reason) = parse_config(&obs, !json_file);
        let servers_value = document.as_ref().and_then(|d| d.get("mcpServers"));
        let servers = mapping(servers_value);
        if parse_reason.is_some() || (servers_value.is_some() && servers.is_none()) {
            checks.push(check(
                &id,
                &root_target,
                vec![("scope", s(source.scope)), ("execution", s("completed")), ("health", s("error")), ("evidenceLevel", s("observed")), ("reasonCode", s(parse_reason.unwrap_or("mcp_servers_not_mapping")))],
            ));
            continue;
        }
        let mut names: Vec<&String> = servers.map(|m| m.keys().collect()).unwrap_or_default();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let disabled: Vec<String> = match document.as_ref().and_then(|d| d.get("disabledServers")) {
            Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        };
        if names.len() > 1000 {
            checks.push(check(
                &id,
                &root_target,
                vec![("scope", s(source.scope)), ("execution", s("blocked")), ("health", s("unknown")), ("evidenceLevel", s("observed")), ("reasonCode", s("limit_exceeded"))],
            ));
        }
        for name in names.iter().take(1000) {
            let server = mapping(servers.and_then(|m| m.get(name.as_str())));
            for field in ["autoload", "enabled"] {
                let digest = canonical_digest(&[name]);
                let target_id = format!("t1:mcp:{}:{}:n{digest}:{field}", source.root.root_id, source.scope);
                let before = server.and_then(|m| m.get(field)).cloned();
                let bool_or_none = |k: &str| server.and_then(|m| m.get(k)).is_none_or(Value::is_boolean);
                let valid = server.is_some() && bool_or_none("enabled") && bool_or_none("autoload");
                let mut ev = vec![("present", json!(before.is_some())), ("runtimeProbed", json!(false))];
                if let Some(Value::Bool(b)) = server.and_then(|m| m.get("enabled")) {
                    ev.push(("enabled", json!(b)));
                }
                if let Some(Value::Bool(b)) = server.and_then(|m| m.get("autoload")) {
                    ev.push(("autoload", json!(b)));
                }
                if valid {
                    let cfg = Value::Object(server.cloned().unwrap_or_default());
                    ev.push(("startupStatus", s(compute_autoload_status(name, &cfg, &disabled).as_str())));
                }
                checks.push(check(
                    &format!("mcp.{}.n{digest}.{field}", source.scope),
                    &target_id,
                    vec![
                        ("scope", s(source.scope)),
                        ("execution", s("completed")),
                        ("health", s(if valid { "ok" } else { "error" })),
                        ("evidenceLevel", s("observed")),
                        ("reasonCode", s(if valid { "mcp_static_policy_valid" } else { "mcp_invalid_policy" })),
                        ("evidence", evidence(ev)),
                        ("remediationIds", json!(["mcp.set-startup-policy"])),
                    ],
                ));
            }
        }
        if names.is_empty() {
            checks.push(check(
                &id,
                &root_target,
                vec![("scope", s(source.scope)), ("execution", s("completed")), ("health", s("not_applicable")), ("evidenceLevel", s("observed")), ("reasonCode", s("mcp_no_servers"))],
            ));
        }
    }
    checks
}

pub fn collect_credentials(ctx: &Context) -> Vec<Value> {
    let target_id = format!("t1:credentials:{}", ctx.agent_root.root_id);
    match std::fs::symlink_metadata(ctx.paths.agent_db()) {
        Ok(stat) => {
            let odd = stat.file_type().is_symlink() || !stat.is_file();
            vec![check(
                "credentials.storage",
                &target_id,
                vec![
                    ("execution", s("completed")),
                    ("health", s(if odd { "warning" } else { "ok" })),
                    ("evidenceLevel", s("observed")),
                    ("reasonCode", s(if odd { "credential_storage_not_regular" } else { "credential_storage_present" })),
                    ("evidence", evidence(vec![("present", json!(true)), ("contentsRead", json!(false)), ("authenticationProbed", json!(false))])),
                ],
            )]
        }
        Err(e) => {
            let errno = io_errno(&e);
            let absent = errno == "ENOENT";
            vec![check(
                "credentials.storage",
                &target_id,
                vec![
                    ("execution", s(if absent { "completed" } else { "blocked" })),
                    ("health", s(if absent { "not_applicable" } else { "unknown" })),
                    ("evidenceLevel", s("observed")),
                    ("reasonCode", s(if absent { "credential_storage_absent" } else { "credential_storage_unreadable" })),
                    ("evidence", evidence(vec![("errno", s(errno)), ("contentsRead", json!(false)), ("authenticationProbed", json!(false))])),
                ],
            )]
        }
    }
}

pub fn collect_installation(ctx: &Context) -> Vec<Value> {
    let base = ctx.executable.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let target_id = format!("t1:binary:{}:standalone:p{}", ctx.install_root.root_id, canonical_digest(&[&base]));
    match std::fs::symlink_metadata(&ctx.executable) {
        Ok(stat) => {
            let file = stat.is_file();
            vec![check(
                "installation.current",
                &target_id,
                vec![
                    ("execution", s("completed")),
                    ("health", s(if file { "ok" } else { "error" })),
                    ("evidenceLevel", s("observed")),
                    ("reasonCode", s(if file { "installation_entry_present" } else { "installation_entry_not_regular" })),
                    ("evidence", evidence(vec![("channel", s("standalone")), ("version", s(crate::VERSION)), ("present", json!(true))])),
                    ("remediationIds", json!(["install.restore-binary"])),
                ],
            )]
        }
        Err(e) => vec![check(
            "installation.current",
            &target_id,
            vec![
                ("execution", s("blocked")),
                ("health", s("unknown")),
                ("evidenceLevel", s("observed")),
                ("reasonCode", s("installation_entry_unreadable")),
                ("evidence", evidence(vec![("errno", s(io_errno(&e)))])),
            ],
        )],
    }
}

/// 원본 `collectManagedLinks`: 단독 설치(`cliPath` 없음)는 관리형 별칭이 없다고 답한다.
pub fn collect_links(ctx: &Context) -> Vec<Value> {
    vec![check(
        "link.managed",
        &format!("t1:link:{}:not-applicable", ctx.install_root.root_id),
        vec![
            ("execution", s("completed")),
            ("health", s("not_applicable")),
            ("evidenceLevel", s("not_probed")),
            ("reasonCode", s("managed_link_standalone_install")),
            ("evidence", evidence(vec![("present", json!(false))])),
        ],
    )]
}

const SERVICES: [&str; 4] = ["broker", "telegram", "discord", "slack"];
const SLOTS: [&str; 3] = ["discovery", "owner-lock", "startup-marker"];

/// 서비스별 관측: 상태·소유자 파일, 디렉터리 소유자(broker), 시작 표지(telegram).
struct ServiceObs {
    state: Observation,
    owner: Observation,
    directory_owner: Option<DirObs>,
    startup_marker: Option<Observation>,
}

enum DirObs {
    Directory { mode: u32 },
    Failed(Observation),
}

/// 원본 `checkParents`: 루트에서 파일까지 중간 폴더가 심볼릭 링크이거나 폴더가 아니면 실패.
fn check_parents(root: &Path, file: &Path) -> Option<Observation> {
    let rel = file.strip_prefix(root).ok()?;
    let comps: Vec<_> = rel.components().collect();
    let mut current = root.to_path_buf();
    let mut dirs: Vec<std::path::PathBuf> = vec![current.clone()];
    for c in comps.iter().take(comps.len().saturating_sub(1)) {
        current.push(c.as_os_str());
        dirs.push(current.clone());
    }
    for d in dirs {
        match std::fs::symlink_metadata(&d) {
            Ok(m) if m.file_type().is_symlink() => return Some(Observation::Failed { status: "symlink", errno: None }),
            Ok(m) if !m.is_dir() => return Some(Observation::Failed { status: "unreadable", errno: Some("ENOTDIR") }),
            Ok(_) => {}
            Err(e) => {
                let errno = io_errno(&e);
                return Some(Observation::Failed { status: if errno == "ENOENT" { "missing" } else { "unreadable" }, errno: Some(errno) });
            }
        }
    }
    None
}

fn read_service_file(root: &Path, file: &Path) -> Observation {
    check_parents(root, file).unwrap_or_else(|| read_file(file, 128 * 1024))
}

fn read_service_dir(root: &Path, dir: &Path) -> DirObs {
    if let Some(f) = check_parents(root, dir) {
        return DirObs::Failed(f);
    }
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => DirObs::Failed(Observation::Failed { status: "symlink", errno: None }),
        Ok(m) if !m.is_dir() => DirObs::Failed(Observation::Failed { status: "not_regular", errno: None }),
        Ok(m) => {
            use std::os::unix::fs::MetadataExt;
            DirObs::Directory { mode: m.mode() }
        }
        Err(e) => {
            let errno = io_errno(&e);
            DirObs::Failed(Observation::Failed { status: if errno == "ENOENT" { "missing" } else { "unreadable" }, errno: Some(errno) })
        }
    }
}

fn read_service(root: &Path, service: &str) -> ServiceObs {
    match service {
        "broker" => ServiceObs {
            state: read_service_file(root, &root.join("sdk/broker.json")),
            owner: read_service_file(root, &root.join("sdk/broker.lock/owner.json")),
            directory_owner: Some(read_service_dir(root, &root.join("sdk/broker.lock"))),
            startup_marker: None,
        },
        "telegram" => {
            let dir = root.join("notifications");
            ServiceObs {
                state: read_service_file(root, &dir.join("telegram-daemon.state.json")),
                owner: read_service_file(root, &dir.join("telegram-daemon.lock")),
                directory_owner: None,
                startup_marker: Some(read_service_file(root, &dir.join("telegram-daemon.steal"))),
            }
        }
        other => {
            let dir = root.join("sdk/daemons").join(other);
            ServiceObs { state: read_service_file(root, &dir.join("state.json")), owner: read_service_file(root, &dir.join("owner.lock")), directory_owner: None, startup_marker: None }
        }
    }
}

/// 원본 `parseServiceRecord`: JSON 매핑이면 `Some`.
fn service_record(obs: &Observation) -> bool {
    match obs {
        Observation::Read { text, .. } => matches!(serde_json::from_str::<Value>(text), Ok(Value::Object(_))),
        _ => false,
    }
}

/// 슬롯의 산출물 관측(원본 `serviceArtifactObservation`). 없으면 `None`.
fn slot_artifact<'a>(obs: &'a ServiceObs, slot: &str) -> Option<ArtifactRef<'a>> {
    match slot {
        "discovery" => Some(ArtifactRef::File(&obs.state)),
        "owner-lock" => Some(match &obs.directory_owner {
            Some(DirObs::Directory { mode }) => ArtifactRef::Directory(*mode),
            Some(DirObs::Failed(f)) => ArtifactRef::File(f),
            None => ArtifactRef::File(&obs.owner),
        }),
        _ => obs.startup_marker.as_ref().map(ArtifactRef::File),
    }
}

enum ArtifactRef<'a> {
    File(&'a Observation),
    Directory(u32),
}

/// 원본 `collectServiceTargets`: 메타데이터만 읽는다(연결·프로세스 조사·소유권 획득 없음).
pub fn collect_services(ctx: &Context) -> Vec<Value> {
    let mut checks = Vec::new();
    let root = PathBuf::from(&ctx.agent_root.locator);
    let root_id = ctx.agent_root.root_id.clone();
    for service in SERVICES {
        let obs = read_service(&root, service);
        let target_id = format!("t1:service:{root_id}:{service}");
        for slot in SLOTS {
            let artifact_id = format!("t1:artifact:{root_id}:{service}:{slot}");
            let artifact = slot_artifact(&obs, slot);
            let Some(artifact) = artifact else { continue };
            let (status, present, malformed, errno, mode) = match &artifact {
                ArtifactRef::Directory(mode) => ("directory", true, false, None, Some(*mode)),
                ArtifactRef::File(o) => (o.status(), matches!(o, Observation::Read { .. }), matches!(o, Observation::Read { .. }) && !service_record(o), o.errno(), None),
            };
            let missing = status == "missing";
            let mut ev = vec![("present", json!(present)), ("runtimeProbed", json!(false)), ("authenticationProbed", json!(false))];
            if let Some(m) = mode {
                ev.push(("fileKind", s("directory")));
                ev.push(("mode", json!(m & 0o777)));
            }
            if let Some(e) = errno {
                ev.push(("errno", s(e)));
            }
            checks.push(check(
                &format!("service.{service}.{slot}"),
                &artifact_id,
                vec![
                    ("execution", s(if present || missing { "completed" } else { "blocked" })),
                    ("health", s(if malformed { "error" } else if present { "ok" } else if missing { "not_applicable" } else { "unknown" })),
                    ("evidenceLevel", s("observed")),
                    ("reasonCode", json!(if malformed { "service_metadata_invalid".to_string() } else if present { "service_artifact_present".to_string() } else { format!("service_artifact_{status}") })),
                    ("evidence", evidence(ev)),
                    ("remediationIds", json!(if present { vec!["service.detach-owned-stale-artifact"] } else { vec![] })),
                ],
            ));
        }
        let state_read = matches!(obs.state, Observation::Read { .. });
        let state_missing = obs.state.status() == "missing";
        checks.push(check(
            &format!("service.{service}.owner"),
            &target_id,
            vec![
                ("execution", s(if state_read || state_missing { "completed" } else { "blocked" })),
                ("health", s(if state_missing { "not_applicable" } else if state_read { "ok" } else { "unknown" })),
                ("evidenceLevel", s("observed")),
                ("reasonCode", s("service_metadata_only")),
                ("evidence", evidence(vec![("present", json!(state_read)), ("runtimeProbed", json!(false)), ("authenticationProbed", json!(false))])),
                ("remediationIds", json!(if state_read { vec!["service.restart-owned"] } else { vec![] })),
            ],
        ));
    }
    checks
}

/// 플러그인 디렉터리(원본 `getPluginsDir` = `rootSubdir("plugins","data")`): 기본 프로필이고 `$XDG_DATA_HOME/gjc`가 있으면 그 아래, 아니면 설정 뿌리 아래(`dirs.ts:455`).
fn plugins_dir(paths: &Paths) -> PathBuf {
    let default_profile = paths.agent_dir() == paths.config_root().join("agent");
    if default_profile
        && let Some(xdg) = std::env::var("XDG_DATA_HOME").ok().filter(|v| !v.is_empty())
    {
        let joined = Path::new(&xdg).join("gjc");
        if joined.exists() {
            return joined.join("plugins");
        }
    }
    paths.config_root().join("plugins")
}

fn parse_json_mapping(obs: &Observation) -> Option<Map<String, Value>> {
    match obs {
        Observation::Read { text, .. } => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        },
        _ => None,
    }
}

fn registry_failure(source: &Source, family: &str, obs: &Observation, malformed: bool) -> Value {
    let missing = obs.status() == "missing";
    let mut ev = vec![("present", json!(matches!(obs, Observation::Read { .. }))), ("runtimeProbed", json!(false))];
    if let Some(e) = obs.errno() {
        ev.push(("errno", s(e)));
    }
    check(
        &format!("plugin.{family}.{}.registry", source.scope),
        &format!("t1:plugin-registry:{}:{family}:{}", source.root.root_id, source.scope),
        vec![
            ("scope", s(source.scope)),
            ("execution", s(if malformed || missing { "completed" } else { "blocked" })),
            ("health", s(if malformed { "error" } else if missing { "not_applicable" } else { "unknown" })),
            ("evidenceLevel", s("observed")),
            ("reasonCode", json!(if malformed { "plugin_registry_invalid".to_string() } else { format!("plugin_registry_{}", obs.status()) })),
            ("evidence", evidence(ev)),
        ],
    )
}

struct PluginEntry {
    name: String,
    enabled: Option<Value>,
}

fn add_entries(source: &Source, family: &'static str, entries: Vec<PluginEntry>, checks: &mut Vec<Value>) {
    if entries.len() > 1000 {
        checks.push(check(
            &format!("plugin.{family}.{}.coverage", source.scope),
            &format!("t1:plugin-registry:{}:{family}:{}", source.root.root_id, source.scope),
            vec![
                ("scope", s(source.scope)),
                ("execution", s("blocked")),
                ("health", s("unknown")),
                ("evidenceLevel", s("observed")),
                ("reasonCode", s("limit_exceeded")),
                ("evidence", evidence(vec![("count", json!(1000))])),
            ],
        ));
    }
    for entry in entries.into_iter().take(1000) {
        if entry.name.is_empty() || entry.name.encode_utf16().count() > 256 {
            continue;
        }
        let digest = canonical_digest(&[&entry.name]);
        let target_id = format!("t1:plugin:{}:{family}:{}:n{digest}", source.root.root_id, source.scope);
        let valid = entry.enabled.as_ref().is_none_or(Value::is_boolean);
        checks.push(check(
            &format!("plugin.{family}.{}.n{digest}", source.scope),
            &target_id,
            vec![
                ("scope", s(source.scope)),
                ("execution", s("completed")),
                ("health", s(if valid { "ok" } else { "error" })),
                ("evidenceLevel", s("observed")),
                ("reasonCode", s(if valid { "plugin_registry_entry_observed" } else { "plugin_enabled_invalid" })),
                ("evidence", evidence(vec![("enabled", json!(entry.enabled != Some(Value::Bool(false)))), ("sourceClass", s(family)), ("runtimeProbed", json!(false))])),
                ("remediationIds", json!(["plugin.quarantine-selected", "plugin.restore-known-artifact"])),
            ],
        ));
    }
}

/// 원본 `collectPluginTargets`: 등록부만 읽는다(소스 해석·실행 없음).
pub fn collect_plugins(ctx: &Context) -> Vec<Value> {
    let mut checks = Vec::new();
    let plugins = plugins_dir(&ctx.paths);
    let npm = read_file(&plugins.join("gjc-plugins.lock.json"), DOCTOR_FILE_LIMIT);
    let npm_registry = parse_json_mapping(&npm);
    let npm_plugins = mapping(npm_registry.as_ref().and_then(|r| r.get("plugins"))).cloned();
    let marketplace_path = plugins.join("installed_plugins.json");
    let marketplace = read_file(&marketplace_path, DOCTOR_FILE_LIMIT);
    let marketplace_registry = parse_json_mapping(&marketplace);
    let marketplace_plugins = mapping(marketplace_registry.as_ref().and_then(|r| r.get("plugins"))).cloned();
    for source in ctx.sources.clone() {
        let gjc = read_file(&PathBuf::from(&source.root.locator).join("gjc-plugins").join("registry.json"), DOCTOR_FILE_LIMIT);
        let registry = parse_json_mapping(&gjc);
        if !matches!(gjc, Observation::Read { .. }) {
            checks.push(registry_failure(&source, "gjc", &gjc, false));
        } else {
            let ok = registry.as_ref().is_some_and(|r| r.get("version") == Some(&json!(1)) && r.get("scope").and_then(Value::as_str) == Some(source.scope) && matches!(r.get("plugins"), Some(Value::Array(_))));
            if !ok {
                checks.push(registry_failure(&source, "gjc", &gjc, true));
            } else if let Some(Value::Array(list)) = registry.as_ref().and_then(|r| r.get("plugins")) {
                let mut entries = Vec::new();
                let mut malformed = false;
                for raw in list {
                    let entry = mapping(Some(raw));
                    let valid = entry.is_some_and(|e| e.get("name").is_some_and(Value::is_string) && e.get("scope").and_then(Value::as_str) == Some(source.scope));
                    let Some(entry) = entry.filter(|_| valid) else {
                        malformed = true;
                        continue;
                    };
                    entries.push(PluginEntry {
                        name: entry.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                        enabled: entry.get("enabled").cloned(),
                    });
                }
                if malformed {
                    checks.push(registry_failure(&source, "gjc", &gjc, true));
                }
                add_entries(&source, "gjc", entries, &mut checks);
            }
        }
        if !matches!(npm, Observation::Read { .. }) {
            checks.push(registry_failure(&source, "npm", &npm, false));
        } else if let Some(npm_plugins) = &npm_plugins {
            let mut disabled: Vec<Value> = Vec::new();
            let mut valid_overrides = true;
            if source.scope == "project" {
                let overrides = read_file(&Paths::project_agent_dir(&ctx.cwd).join("plugin-overrides.json"), DOCTOR_FILE_LIMIT);
                let parsed = parse_json_mapping(&overrides);
                let bad = overrides.status() != "missing"
                    && (!matches!(overrides, Observation::Read { .. }) || parsed.is_none() || parsed.as_ref().is_some_and(|p| p.get("disabled").is_some() && !matches!(p.get("disabled"), Some(Value::Array(_)))));
                if bad {
                    checks.push(registry_failure(&source, "npm", &overrides, matches!(overrides, Observation::Read { .. })));
                    valid_overrides = false;
                } else if let Some(Value::Array(a)) = parsed.as_ref().and_then(|p| p.get("disabled")) {
                    disabled = a.clone();
                }
            }
            if valid_overrides {
                let entries = npm_plugins
                    .iter()
                    .map(|(name, value)| PluginEntry {
                        name: name.clone(),
                        enabled: if disabled.contains(&json!(name)) { Some(json!(false)) } else { mapping(Some(value)).and_then(|m| m.get("enabled")).cloned() },
                    })
                    .collect();
                add_entries(&source, "npm", entries, &mut checks);
            }
        } else {
            checks.push(registry_failure(&source, "npm", &npm, true));
        }
        if !matches!(marketplace, Observation::Read { .. }) {
            checks.push(registry_failure(&source, "marketplace", &marketplace, false));
        } else if marketplace_plugins.is_none() || marketplace_registry.as_ref().and_then(|r| r.get("version")) != Some(&json!(2)) {
            checks.push(registry_failure(&source, "marketplace", &marketplace, true));
        } else if let Some(mp) = &marketplace_plugins {
            let mut entries = Vec::new();
            let mut malformed = false;
            for (name, values) in mp {
                let Value::Array(values) = values else {
                    malformed = true;
                    continue;
                };
                for raw in values {
                    let Some(value) = mapping(Some(raw)) else {
                        malformed = true;
                        continue;
                    };
                    if value.get("scope").and_then(Value::as_str) == Some(source.scope) {
                        entries.push(PluginEntry { name: name.clone(), enabled: value.get("enabled").cloned() });
                    }
                }
            }
            if malformed {
                checks.push(registry_failure(&source, "marketplace", &marketplace, true));
            }
            add_entries(&source, "marketplace", entries, &mut checks);
        }
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc는_주석과_꼬리_쉼표를_허용한다() {
        let text = "// c\n{\"a\":{\"b\":\"x // y,\",},/* z */ }";
        let value: Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(value, json!({"a": {"b": "x // y,"}}));
    }

    #[test]
    fn 정규_해시는_원본_정규_json_배열의_sha256이다() {
        // python: sha256(json.dumps(["gjc-doctor-logical-id-v1","n","a/b"], separators=(",",":")))
        assert_eq!(canonical_digest(&["n", "a/b"]), "1fab1aebe2ddf3afecfb46cea3bfa04644b2fe0da60523366c8bc5115c4a33b8");
    }
}

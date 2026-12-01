//! 설정과 변경 게이트. 원본 `coordinator-mcp/policy.ts` 48-227(설정), 334-342(변경 게이트).
//! 아직 읽지 않는 값: `GJC_COORDINATOR_MCP_CODEX_TOKEN_ROOT`(S4). 세션 유휴 TTL·점검 주기는 원본 `parsePositiveIntMs`(policy.ts 100-104)대로 읽는다.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::contract::MutationClass;
use crate::env::Env;
use crate::errors::Failure;
use crate::util::{js_trim, parse_positive_int, path_join, path_resolve};

const DEFAULT_ARTIFACT_BYTE_CAP: usize = 64 * 1024;
const MAX_ARTIFACT_BYTE_CAP: usize = 1024 * 1024;
/// 원본 session-reaper.ts 22-25.
pub const DEFAULT_SESSION_IDLE_TTL_MS: u64 = 30 * 60_000;
pub const DEFAULT_SESSION_SWEEP_INTERVAL_MS: u64 = 5 * 60_000;
pub const MIN_SESSION_IDLE_TTL_MS: u64 = 60_000;
pub const MIN_SESSION_SWEEP_INTERVAL_MS: u64 = 30_000;

pub const ENV_WORKDIR_ROOTS: &str = "GJC_COORDINATOR_MCP_WORKDIR_ROOTS";
pub const ENV_MUTATIONS: &str = "GJC_COORDINATOR_MCP_MUTATIONS";
pub const ENV_MUTATIONS_LEGACY: &str = "GJC_COORDINATOR_MCP_ENABLE_MUTATION_CLASSES";
pub const ENV_ARTIFACT_BYTE_CAP: &str = "GJC_COORDINATOR_MCP_ARTIFACT_BYTE_CAP";
pub const ENV_ARTIFACT_BYTE_CAP_LEGACY: &str = "GJC_COORDINATOR_MCP_ARTIFACT_MAX_BYTES";
pub const ENV_PROFILE: &str = "GJC_COORDINATOR_MCP_PROFILE";
pub const ENV_REPO: &str = "GJC_COORDINATOR_MCP_REPO";
pub const ENV_STATE_ROOT: &str = "GJC_COORDINATOR_MCP_STATE_ROOT";
pub const ENV_SESSION_COMMAND: &str = "GJC_COORDINATOR_MCP_SESSION_COMMAND";
pub const ENV_SESSION_ID: &str = "GJC_SESSION_ID";

/// 원본 `CoordinatorNamespace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace {
    pub profile: Option<String>,
    pub repo: Option<String>,
    /// `ns1_<sha256 앞 32 hex>`.
    pub identity: String,
}

/// 원본 `CoordinatorMcpConfig`(S1이 쓰는 칸만).
#[derive(Debug, Clone)]
pub struct Config {
    pub allowed_roots: Vec<PathBuf>,
    pub mutation_classes: HashSet<MutationClass>,
    pub artifact_byte_cap: usize,
    pub namespace: Namespace,
    pub state_root: PathBuf,
    pub session_command: Option<String>,
    /// 원본 `managedWorktreeRoots`: 허용 루트마다 GJC가 관리하는 워크트리 루트.
    pub managed_worktree_roots: Vec<PathBuf>,
    pub require_worktree: bool,
    pub force_stop_enabled: bool,
    /// 원본 `sessionIdleTtlMs`(기본 30분, 하한 60초).
    pub session_idle_ttl_ms: u64,
    /// 원본 `sessionSweepIntervalMs`(기본 5분, 하한 30초).
    pub session_sweep_interval_ms: u64,
}

/// 원본 `parsePositiveIntMs`.
fn parse_positive_int_ms(value: Option<&str>, fallback: u64, floor: u64) -> u64 {
    parse_positive_int(value).map_or(fallback, |parsed| parsed.max(floor))
}

fn parse_bool(value: Option<&str>) -> bool {
    matches!(js_trim(value.unwrap_or("")).to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// 원본 `trustedManagedWorktreeDir`: 운영자 값만 쓴다. 프로젝트 `.env`가 선언한 같은 값은 버린다.
fn trusted_managed_worktree_dir(env: &Env) -> Option<String> {
    let raw = env.get("GJC_WORKTREE_DIR").filter(|v| !v.is_empty())?;
    let trimmed = js_trim(raw);
    if let Some(declared) = env.declared("GJC_WORKTREE_DIR")
        && (declared == raw || declared == trimmed)
    {
        return None;
    }
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 원본 `resolveManagedWorktreeRoot`.
fn resolve_managed_worktree_root(root: &Path, configured: Option<&str>, cwd: &Path) -> PathBuf {
    let template = configured.map(js_trim).filter(|v| !v.is_empty()).unwrap_or("{repo}/.worktrees");
    let home = std::env::var("HOME").unwrap_or_default();
    let template = match template.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
        _ => template.to_string(),
    };
    let base = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let resolved = template.replace("{repo}", &base);
    if resolved.starts_with('/') {
        path_resolve(&resolved, cwd)
    } else {
        let parent = root.parent().unwrap_or(Path::new("/"));
        path_resolve(&format!("{}/{resolved}", parent.display()), cwd)
    }
}

/// 원본 `parseRootList`: `[\n,;]+`를 `:`로 바꾼 뒤 `:`로 나누고 자르고 빈 것을 뺀다.
fn parse_root_list(value: Option<&str>) -> Vec<String> {
    let mut normalized = String::new();
    let mut in_separator = false;
    for c in value.unwrap_or("").chars() {
        if matches!(c, '\n' | ',' | ';') {
            if !in_separator {
                normalized.push(':');
            }
            in_separator = true;
        } else {
            normalized.push(c);
            in_separator = false;
        }
    }
    normalized.split(':').map(js_trim).filter(|p| !p.is_empty()).map(str::to_string).collect()
}

/// 원본 `parseList`: `[\n,;:]+`로 나눈다.
fn parse_list(value: Option<&str>) -> Vec<String> {
    value.unwrap_or("").split(['\n', ',', ';', ':']).map(js_trim).filter(|p| !p.is_empty()).map(str::to_string).collect()
}

fn parse_mutation_classes(value: Option<&str>) -> HashSet<MutationClass> {
    let mut classes = HashSet::new();
    for raw in parse_list(value) {
        let normalized = raw.to_lowercase();
        match normalized.as_str() {
            "all" => classes.extend([MutationClass::Sessions, MutationClass::Questions, MutationClass::Reports]),
            "session" | "prompt" | "sessions" => {
                classes.insert(MutationClass::Sessions);
            }
            "question" | "questions" => {
                classes.insert(MutationClass::Questions);
            }
            "report" | "reports" => {
                classes.insert(MutationClass::Reports);
            }
            _ => {}
        }
    }
    classes
}

fn parse_byte_cap(value: Option<&str>) -> usize {
    parse_positive_int(value).map_or(DEFAULT_ARTIFACT_BYTE_CAP, |parsed| parsed.min(MAX_ARTIFACT_BYTE_CAP as u64) as usize)
}

/// 원본 `cleanScope`: 자르고, `[^a-zA-Z0-9_.-]+`를 `-`로, 100자까지.
fn clean_scope(value: Option<&str>) -> Option<String> {
    let trimmed = js_trim(value?);
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut in_run = false;
    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    out.truncate(100);
    (!out.is_empty()).then_some(out)
}

/// 원본 `canonicalJson`이 이 값에 내는 문자열(문자열·null·불리언).
fn canonical_scalar(value: &Option<&str>) -> String {
    match value {
        Some(text) => serde_json::to_string(text).unwrap_or_default(),
        None => "null".into(),
    }
}

/// 원본 `coordinatorNamespaceIdentity`: `ns1_` + sha256(canonicalJson{profile_exact, profile_present, repo_exact, repo_present})의 앞 32 hex.
pub fn namespace_identity(profile: Option<&str>, repo: Option<&str>) -> String {
    let canonical = format!(
        "{{\"profile_exact\":{},\"profile_present\":{},\"repo_exact\":{},\"repo_present\":{}}}",
        canonical_scalar(&profile),
        profile.is_some(),
        canonical_scalar(&repo),
        repo.is_some()
    );
    let digest = Sha256::digest(canonical.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("ns1_{}", &hex[..32])
}

/// 원본 `defaultCoordinatorMcpStateRoot`: 세션 id가 있으면 `<cwd>/.gjc/_session-<인코딩>/state/coordinator-mcp`.
fn default_state_root(cwd: &Path, gjc_session_id: Option<&str>) -> PathBuf {
    let gjc_root = path_join(cwd, &[".gjc"]);
    match gjc_session_id {
        Some(id) => {
            let segment = gjc_sdk_state::js::encode_uri_component(id).replace('.', "%2E");
            path_join(&gjc_root, &[&format!("_session-{segment}"), "state", "coordinator-mcp"])
        }
        None => path_join(&gjc_root, &["state", "coordinator-mcp"]),
    }
}

/// 원본 `buildCoordinatorMcpConfig(env)`.
pub fn build_config(env: &Env, cwd: &Path) -> Config {
    let state_override = env.get(ENV_STATE_ROOT).map(js_trim).filter(|v| !v.is_empty());
    let gjc_session_id = env.get(ENV_SESSION_ID).map(js_trim).filter(|v| !v.is_empty());
    let state_root = match state_override {
        Some(root) => root.to_string(),
        None => default_state_root(cwd, gjc_session_id).display().to_string(),
    };
    let profile = env.get(ENV_PROFILE);
    let repo = env.get(ENV_REPO);
    Config {
        allowed_roots: parse_root_list(env.get(ENV_WORKDIR_ROOTS)).iter().map(|root| path_resolve(root, cwd)).collect(),
        mutation_classes: parse_mutation_classes(env.get(ENV_MUTATIONS).or_else(|| env.get(ENV_MUTATIONS_LEGACY))),
        artifact_byte_cap: parse_byte_cap(env.get(ENV_ARTIFACT_BYTE_CAP).or_else(|| env.get(ENV_ARTIFACT_BYTE_CAP_LEGACY))),
        namespace: Namespace { profile: clean_scope(profile), repo: clean_scope(repo), identity: namespace_identity(profile, repo) },
        state_root: path_resolve(&state_root, cwd),
        session_command: env.get(ENV_SESSION_COMMAND).map(js_trim).filter(|v| !v.is_empty()).map(str::to_string),
        managed_worktree_roots: parse_root_list(env.get(ENV_WORKDIR_ROOTS)).iter().map(|root| resolve_managed_worktree_root(&path_resolve(root, cwd), trusted_managed_worktree_dir(env).as_deref(), cwd)).collect(),
        require_worktree: parse_bool(env.get("GJC_COORDINATOR_MCP_REQUIRE_WORKTREE")),
        force_stop_enabled: parse_bool(env.get("GJC_COORDINATOR_MCP_FORCE_STOP")),
        session_idle_ttl_ms: parse_positive_int_ms(env.get("GJC_COORDINATOR_MCP_SESSION_IDLE_TTL_MS"), DEFAULT_SESSION_IDLE_TTL_MS, MIN_SESSION_IDLE_TTL_MS),
        session_sweep_interval_ms: parse_positive_int_ms(env.get("GJC_COORDINATOR_MCP_SESSION_SWEEP_INTERVAL_MS"), DEFAULT_SESSION_SWEEP_INTERVAL_MS, MIN_SESSION_SWEEP_INTERVAL_MS),
    }
}

/// 원본 `requireCoordinatorMutation`: 등급이 꺼져 있으면 `coordinator_mutation_class_disabled:<등급>`, `allow_mutation`이 정확히 `true`가 아니면
/// `coordinator_mutation_call_not_allowed:<등급>`.
pub fn require_mutation(config: &Config, class: MutationClass, args: &Value) -> Result<(), Failure> {
    if !config.mutation_classes.contains(&class) {
        return Err(Failure::message(format!("coordinator_mutation_class_disabled:{}", class.name())));
    }
    if args.get("allow_mutation") != Some(&json!(true)) {
        return Err(Failure::message(format!("coordinator_mutation_call_not_allowed:{}", class.name())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> Env {
        Env::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
    }

    #[test]
    fn namespace_id_matches_original_measurement() {
        // 0단계 실측: PROFILE=cmp REPO=cmp → ns1_c85704db8ebe8aa3011906c6b15bddc1.
        assert_eq!(namespace_identity(Some("cmp"), Some("cmp")), "ns1_c85704db8ebe8aa3011906c6b15bddc1");
    }

    #[test]
    fn roots_split_on_separators_and_resolve() {
        let config = build_config(&env(&[(ENV_WORKDIR_ROOTS, "a:b,c;d\n e ::")]), Path::new("/w"));
        let roots: Vec<String> = config.allowed_roots.iter().map(|p| p.display().to_string()).collect();
        assert_eq!(roots, ["/w/a", "/w/b", "/w/c", "/w/d", "/w/e"]);
    }

    #[test]
    fn mutation_classes_and_aliases() {
        let classes = |v: &str| parse_mutation_classes(Some(v));
        assert_eq!(classes("all").len(), 3);
        assert_eq!(classes("session,prompt"), HashSet::from([MutationClass::Sessions]));
        assert_eq!(classes("bogus"), HashSet::new());
        assert_eq!(classes("Question:REPORT"), HashSet::from([MutationClass::Questions, MutationClass::Reports]));
        // 빈 문자열도 값이 있는 것으로 본다(`??`): 레거시 변수를 가린다.
        let config = build_config(&env(&[(ENV_MUTATIONS, ""), (ENV_MUTATIONS_LEGACY, "all")]), Path::new("/w"));
        assert!(config.mutation_classes.is_empty());
    }

    #[test]
    fn byte_cap_defaults_and_bounds() {
        assert_eq!(parse_byte_cap(None), 65536);
        assert_eq!(parse_byte_cap(Some("10")), 10);
        assert_eq!(parse_byte_cap(Some("99999999")), 1_048_576);
        assert_eq!(parse_byte_cap(Some("1e6")), 65536);
        assert_eq!(parse_byte_cap(Some("0")), 65536);
    }

    #[test]
    fn scope_cleaning() {
        assert_eq!(clean_scope(Some("my bot!")).as_deref(), Some("my-bot-"));
        assert_eq!(clean_scope(Some("  ")), None);
        assert_eq!(clean_scope(Some(&"x".repeat(150))).map(|s| s.len()), Some(100));
    }

    #[test]
    fn state_root_order_override_session_default() {
        let cwd = Path::new("/w");
        assert_eq!(build_config(&env(&[(ENV_STATE_ROOT, " /s ")]), cwd).state_root, PathBuf::from("/s"));
        assert_eq!(build_config(&env(&[(ENV_SESSION_ID, "abc.def/x y")]), cwd).state_root, PathBuf::from("/w/.gjc/_session-abc%2Edef%2Fx%20y/state/coordinator-mcp"));
        assert_eq!(build_config(&env(&[]), cwd).state_root, PathBuf::from("/w/.gjc/state/coordinator-mcp"));
    }

    #[test]
    fn mutation_gate_order() {
        let mut config = build_config(&env(&[]), Path::new("/w"));
        let args = json!({"allow_mutation": true});
        assert_eq!(require_mutation(&config, MutationClass::Sessions, &args), Err(Failure::message("coordinator_mutation_class_disabled:sessions")));
        config.mutation_classes.insert(MutationClass::Sessions);
        for bad in [json!({}), json!({"allow_mutation": false}), json!({"allow_mutation": "true"}), json!({"allow_mutation": 1}), json!(5)] {
            assert_eq!(require_mutation(&config, MutationClass::Sessions, &bad), Err(Failure::message("coordinator_mutation_call_not_allowed:sessions")));
        }
        assert_eq!(require_mutation(&config, MutationClass::Sessions, &args), Ok(()));
    }
}

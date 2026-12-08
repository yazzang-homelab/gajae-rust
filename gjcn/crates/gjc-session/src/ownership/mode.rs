//! Session ownership mode resolution and test seams.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/session-ownership-mode.ts`:
//! - `off`: no claims and no lock calls; invisible to other processes' claims.
//! - `observe`: claims and the write-path detector run; nothing is refused.
//! - `enforce` (default): claims, counts, and refuses sessions held by another live process.
//!
//! `session.ownership.mode` is global-only (user config layer). `GJC_SESSION_OWNERSHIP` is read
//! only when set by the operator (NOT from a project `.env`) and can only LOWER the configured mode.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

pub const SESSION_OWNERSHIP_MODES: &[&str] = &["off", "observe", "enforce"];
pub const DEFAULT_SESSION_OWNERSHIP_MODE: SessionOwnershipMode = SessionOwnershipMode::Enforce;
pub const SESSION_OWNERSHIP_ENV: &str = "GJC_SESSION_OWNERSHIP";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionOwnershipMode {
    Off = 0,
    Observe = 1,
    Enforce = 2,
}

impl SessionOwnershipMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "observe" => Some(Self::Observe),
            "enforce" => Some(Self::Enforce),
            _ => None,
        }
    }

    const fn rank(self) -> u8 {
        self as u8
    }
}

impl Default for SessionOwnershipMode {
    fn default() -> Self {
        DEFAULT_SESSION_OWNERSHIP_MODE
    }
}

/// Effective mode: the setting (invalid/missing reads as default `enforce`), lowered by
/// `override_val` when that is a valid, lower mode. `override_val` NEVER raises the mode.
pub fn resolve_session_ownership_mode(
    setting: Option<&str>,
    override_val: Option<&str>,
) -> SessionOwnershipMode {
    let configured = setting
        .and_then(SessionOwnershipMode::parse)
        .unwrap_or(DEFAULT_SESSION_OWNERSHIP_MODE);
    if configured == SessionOwnershipMode::Off {
        return SessionOwnershipMode::Off;
    }
    let lowered = override_val.and_then(|v| SessionOwnershipMode::parse(&v.trim().to_ascii_lowercase()));
    match lowered {
        Some(l) if l.rank() < configured.rank() => l,
        _ => configured,
    }
}

/// Snapshot of project `.env` declarations for provenance checking.
#[derive(Debug, Clone, Default)]
pub struct ProjectDotenvSnapshot {
    pub declared: HashMap<String, String>,
    pub incomplete: bool,
}

impl ProjectDotenvSnapshot {
    /// Load `.env`, `.env.development`, `.env.local`, `.env.development.local` in `cwd`.
    pub fn from_dir(cwd: &Path) -> Self {
        const PROJECT_FILES: [&str; 4] =
            [".env", ".env.development", ".env.local", ".env.development.local"];
        let mut declared = HashMap::new();
        let mut incomplete = false;
        for file in PROJECT_FILES {
            let p = cwd.join(file);
            match std::fs::symlink_metadata(&p) {
                Ok(meta) => {
                    if !meta.is_file() {
                        incomplete = true;
                        continue;
                    }
                    match std::fs::read_to_string(&p) {
                        Ok(text) => {
                            for (k, v) in gjc_core::startup_env::parse_dotenv(&text) {
                                declared.insert(k, v);
                            }
                        }
                        Err(_) => incomplete = true,
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => incomplete = true,
            }
        }
        Self { declared, incomplete }
    }
}

fn is_dynamic_dotenv_value(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'$') {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' || bytes[i] == b'`' {
            return true;
        }
        i += 1;
    }
    false
}

/// `GJC_SESSION_OWNERSHIP` as the operator set it. A value matching a project `.env` declaration
/// (or dynamic declaration, or incomplete snapshot) is ignored.
pub fn trusted_session_ownership_override(
    env_value: Option<&str>,
    snapshot: &ProjectDotenvSnapshot,
) -> Option<String> {
    if snapshot.incomplete {
        return None;
    }
    let raw = env_value?;
    if raw.trim().is_empty() {
        return None;
    }
    if let Some(project_raw) = snapshot.declared.get(SESSION_OWNERSHIP_ENV) {
        if is_dynamic_dotenv_value(project_raw) {
            return None;
        }
        let literal = project_raw.replace("\\$", "$");
        if raw == literal || raw.trim() == literal {
            return None;
        }
    }
    Some(raw.to_string())
}

/// Remove a project-supplied `GJC_SESSION_OWNERSHIP` from `env` before spawning a child process.
pub fn drop_project_supplied_session_ownership_override(
    env: &mut HashMap<String, String>,
    snapshot: &ProjectDotenvSnapshot,
) {
    let Some(val) = env.get(SESSION_OWNERSHIP_ENV).cloned() else { return };
    if trusted_session_ownership_override(Some(&val), snapshot).is_none() {
        env.remove(SESSION_OWNERSHIP_ENV);
    }
}

/// Test-only seams shared by the ownership modules.
#[derive(Default)]
pub struct SessionOwnershipTestHookSlot {
    pub home_override: Option<PathBuf>,
    pub mode: Option<SessionOwnershipMode>,
    pub strict_write_detection: bool,
    pub stats_db_path: Option<PathBuf>,
    pub prune_delay_ms: Option<u64>,
}

static TEST_HOOKS: LazyLock<Mutex<SessionOwnershipTestHookSlot>> =
    LazyLock::new(|| Mutex::new(SessionOwnershipTestHookSlot::default()));

pub fn with_test_hooks<R>(f: impl FnOnce(&mut SessionOwnershipTestHookSlot) -> R) -> R {
    let mut guard = TEST_HOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut guard)
}

pub fn test_home_override() -> Option<PathBuf> {
    with_test_hooks(|h| h.home_override.clone())
}

pub fn test_forced_mode() -> Option<SessionOwnershipMode> {
    with_test_hooks(|h| h.mode)
}

pub fn test_strict_write_detection() -> bool {
    with_test_hooks(|h| h.strict_write_detection)
}

pub fn test_stats_db_path() -> Option<PathBuf> {
    with_test_hooks(|h| h.stats_db_path.clone())
}

pub fn test_prune_delay_ms() -> Option<u64> {
    with_test_hooks(|h| h.prune_delay_ms)
}

/// Setting source callback: `fresh == true` rereads operator `config.yml` from disk.
pub type SessionOwnershipSettingSource = Arc<dyn Fn(bool) -> Option<String> + Send + Sync>;

#[derive(Default)]
struct ModeState {
    cached_override: Option<OverrideRead>,
    setting_source: Option<SessionOwnershipSettingSource>,
}

#[derive(Clone)]
struct OverrideRead {
    value: Option<String>,
}

static LAUNCH_CWD: LazyLock<Option<PathBuf>> = LazyLock::new(|| std::env::current_dir().ok());
static MODE_STATE: LazyLock<Mutex<ModeState>> = LazyLock::new(|| Mutex::new(ModeState::default()));

fn read_override() -> OverrideRead {
    let raw = std::env::var(SESSION_OWNERSHIP_ENV).ok();
    let Some(raw) = raw else {
        return OverrideRead { value: None };
    };
    if raw.trim().is_empty() {
        return OverrideRead { value: None };
    }
    let Some(cwd) = LAUNCH_CWD.as_deref() else {
        return OverrideRead { value: None };
    };
    let snapshot = ProjectDotenvSnapshot::from_dir(cwd);
    OverrideRead { value: trusted_session_ownership_override(Some(&raw), &snapshot) }
}

fn cached_override_value() -> Option<String> {
    let mut guard = MODE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ref cached) = guard.cached_override {
        return cached.value.clone();
    }
    let read = read_override();
    let val = read.value.clone();
    guard.cached_override = Some(read);
    val
}

/// Test-only: forget the cached override so a test can change the environment.
pub fn reset_session_ownership_mode_for_tests() {
    let mut guard = MODE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.cached_override = None;
}

/// Test-only: whether this process has read `GJC_SESSION_OWNERSHIP` since last reset.
pub fn session_ownership_override_was_read() -> bool {
    let guard = MODE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.cached_override.is_some()
}

/// Supply the operator's global `session.ownership.mode` reader.
pub fn set_session_ownership_setting_source(source: Option<SessionOwnershipSettingSource>) {
    let mut guard = MODE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.setting_source = source;
}

/// Default config.yml reader when no explicit setting source was installed: reads
/// `<agent_dir>/config.yml` directly (respecting `home_override` in tests).
fn default_read_global_mode_from_disk() -> Option<String> {
    let config_yml = if let Some(home) = test_home_override() {
        home.join(".gjc").join("agent").join("config.yml")
    } else {
        crate::paths::Paths::from_env().ok()?.config_yml()
    };
    let text = std::fs::read_to_string(&config_yml).ok()?;
    let val: serde_json::Value = serde_yaml_ng::from_str(&text).ok()?;
    val.get("session")?.get("ownership")?.get("mode")?.as_str().map(str::to_string)
}

fn read_setting_source(fresh: bool) -> Option<String> {
    let src = {
        let guard = MODE_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.setting_source.clone()
    };
    match src {
        Some(f) => f(fresh),
        None => default_read_global_mode_from_disk(),
    }
}

/// The mode as the operator has it now on disk, for a refusal decision.
/// Only an explicit lower value in config.yml (or lowering env override) lowers it.
pub fn live_session_ownership_mode() -> SessionOwnershipMode {
    if let Some(forced) = test_forced_mode() {
        return forced;
    }
    let configured = read_setting_source(true)
        .as_deref()
        .and_then(SessionOwnershipMode::parse)
        .unwrap_or(SessionOwnershipMode::Enforce);
    if configured == SessionOwnershipMode::Off {
        return SessionOwnershipMode::Off;
    }
    let ov = cached_override_value();
    resolve_session_ownership_mode(Some(configured.as_str()), ov.as_deref())
}

/// The mode for a refusal decision in a running process: `process_mode` lowered by
/// `live_session_ownership_mode()`. Never raises the mode.
pub fn live_session_ownership_mode_for(process_mode: SessionOwnershipMode) -> SessionOwnershipMode {
    if process_mode == SessionOwnershipMode::Off {
        return SessionOwnershipMode::Off;
    }
    let live = live_session_ownership_mode();
    if live.rank() < process_mode.rank() { live } else { process_mode }
}

/// The mode for this process now. With setting `off` it returns before reading the environment.
pub fn session_ownership_mode() -> SessionOwnershipMode {
    session_ownership_mode_for(None)
}

/// Mode for an explicit `session.ownership.mode` value read from settings, falling back to the
/// global setting source if missing/invalid.
pub fn session_ownership_mode_for(setting: Option<&str>) -> SessionOwnershipMode {
    if let Some(forced) = test_forced_mode() {
        return forced;
    }
    let resolved_setting = match setting.and_then(SessionOwnershipMode::parse) {
        Some(valid) => Some(valid.as_str().to_string()),
        None => read_setting_source(false),
    };
    let configured = resolve_session_ownership_mode(resolved_setting.as_deref(), None);
    // `off` is the kill switch: returns before reading the environment at all.
    if configured == SessionOwnershipMode::Off {
        return SessionOwnershipMode::Off;
    }
    let ov = cached_override_value();
    resolve_session_ownership_mode(resolved_setting.as_deref(), ov.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_mode_only_lowers_never_raises() {
        assert_eq!(resolve_session_ownership_mode(None, None), SessionOwnershipMode::Enforce);
        assert_eq!(resolve_session_ownership_mode(Some("invalid"), None), SessionOwnershipMode::Enforce);
        assert_eq!(resolve_session_ownership_mode(Some("enforce"), Some("observe")), SessionOwnershipMode::Observe);
        assert_eq!(resolve_session_ownership_mode(Some("enforce"), Some("off")), SessionOwnershipMode::Off);
        assert_eq!(resolve_session_ownership_mode(Some("observe"), Some("enforce")), SessionOwnershipMode::Observe);
        assert_eq!(resolve_session_ownership_mode(Some("off"), Some("enforce")), SessionOwnershipMode::Off);
        assert_eq!(resolve_session_ownership_mode(Some("off"), Some("observe")), SessionOwnershipMode::Off);
        assert_eq!(resolve_session_ownership_mode(Some("enforce"), Some("  OBSERVE ")), SessionOwnershipMode::Observe);
    }

    #[test]
    fn project_env_override_is_ignored_and_dropped() {
        let mut snap = ProjectDotenvSnapshot::default();
        snap.declared.insert(SESSION_OWNERSHIP_ENV.into(), "off".into());
        assert_eq!(trusted_session_ownership_override(Some("off"), &snap), None);
        assert_eq!(trusted_session_ownership_override(Some("observe"), &snap).as_deref(), Some("observe"));

        let mut env = HashMap::from([(SESSION_OWNERSHIP_ENV.to_string(), "off".to_string())]);
        drop_project_supplied_session_ownership_override(&mut env, &snap);
        assert!(!env.contains_key(SESSION_OWNERSHIP_ENV));

        let mut incomplete = ProjectDotenvSnapshot { incomplete: true, ..Default::default() };
        assert_eq!(trusted_session_ownership_override(Some("off"), &incomplete), None);
        incomplete.incomplete = false;
        incomplete.declared.insert(SESSION_OWNERSHIP_ENV.into(), "$SOME_VAR".into());
        assert_eq!(trusted_session_ownership_override(Some("observe"), &incomplete), None);
    }
}

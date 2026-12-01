//! bash 도구가 내장 셸에 건네는 환경: 셸 경로·세션 환경·접두사(원본 `utils/shell-config.ts`의 `getShellConfig`)와 셸 스냅샷
//! (원본 `coding-agent/src/utils/shell-snapshot.ts`)을 옮겼다.
//!
//! - 셸 경로: `$SHELL`이 bash·zsh이고 실행할 수 있으면 그것, 아니면 `PATH`의 `bash`·`sh`, 그다음 고정 디렉터리, 끝으로 `sh`.
//!   내장 셸 자체는 brush지만 이 경로는 세션 키와 스냅샷 만들기에 쓰인다(원본도 같다).
//! - 세션 환경: 프로세스 환경에서 이름·값이 안전한 것만, `GJC_SESSION_FILE`·`GJC_MANAGED_OWNER_TRANSCRIPT_PATH`는 빼고,
//!   `SHELL`·`GIT_EDITOR=true`·`GPG_TTY=not a tty`·`GJCCODE=1`·`CLAUDECODE=1`을 얹는다.
//! - 접두사: `PI_SHELL_PREFIX`, 없으면 `CLAUDE_CODE_SHELL_PREFIX`(프로세스 환경만 본다).
//!
//! 원본과 다른 점: 프로젝트 `.env`가 정한 갈고리 변수를 벗기는 처리(`stripProjectSpawnHooks`)는 없다(이 재구현은 cwd `.env`를 환경에 싣지 않는다).
//! 스냅샷 임시 폴더는 원본의 postmortem 정리 대신 `atexit`로 지운다.

use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(2000);
const SNAPSHOT_ROOT_PREFIX: &str = "gjc-shell-snapshots-";

pub struct ShellConfig {
    pub shell: String,
    pub env: BTreeMap<String, String>,
    pub prefix: Option<String>,
}

fn is_executable(path: &str) -> bool {
    let Ok(c) = std::ffi::CString::new(path) else { return false };
    // SAFETY: `c`는 NUL로 끝나는 살아 있는 C 문자열이다.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

fn which(name: &str) -> Option<String> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).map(|d| d.join(name)).find(|p| is_executable(&p.to_string_lossy()) && p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

/// 원본 `resolveBasicShell`.
fn resolve_basic_shell() -> Option<String> {
    for name in ["bash", "sh"] {
        if let Some(found) = which(name) {
            return Some(found);
        }
    }
    for dir in ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
        for name in ["bash", "sh"] {
            let full = Path::new(dir).join(name);
            if full.exists() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn safe_env(name: &str, value: &str) -> bool {
    !name.is_empty() && !name.contains('=') && !name.contains('\0') && !value.contains('\0')
}

fn build_config() -> ShellConfig {
    let user_shell = std::env::var("SHELL").ok();
    let shell = match user_shell {
        Some(s) if (s.contains("bash") || s.contains("zsh")) && is_executable(&s) => s,
        _ => resolve_basic_shell().unwrap_or_else(|| "sh".to_string()),
    };
    let mut env: BTreeMap<String, String> = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).filter(|(k, v)| safe_env(k, v)).collect();
    env.remove("GJC_SESSION_FILE");
    env.remove("GJC_MANAGED_OWNER_TRANSCRIPT_PATH");
    env.insert("SHELL".into(), shell.clone());
    env.insert("GIT_EDITOR".into(), "true".into());
    env.insert("GPG_TTY".into(), "not a tty".into());
    env.insert("GJCCODE".into(), "1".into());
    env.insert("CLAUDECODE".into(), "1".into());
    let prefix = ["PI_SHELL_PREFIX", "CLAUDE_CODE_SHELL_PREFIX"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
    ShellConfig { shell, env, prefix }
}

/// 원본 `getShellConfig`: 처음 한 번 정하고 프로세스가 끝날 때까지 쓴다.
pub fn shell_config() -> &'static ShellConfig {
    static CONFIG: OnceLock<ShellConfig> = OnceLock::new();
    CONFIG.get_or_init(build_config)
}

// ─── 스냅샷 ───

/// 원본 `quotePosixShell`.
fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn rc_file(shell: &str, home: &str) -> PathBuf {
    let name = if shell.contains("zsh") {
        ".zshrc"
    } else if shell.contains("bash") {
        ".bashrc"
    } else {
        ".profile"
    };
    Path::new(home).join(name)
}

/// 원본 `generateSnapshotScript`.
fn snapshot_script(shell: &str, snapshot_path: &str, rc: &Path, has_rc: bool) -> String {
    let is_zsh = shell.contains("zsh");
    let tools = "^(ls|dir|vdir|cat|head|tail|less|more|grep|egrep|fgrep|rg|find|fd|locate|sed|awk|perl|cp|mv|rm|mkdir|rmdir|touch|chmod|chown|ln|pwd|readlink|stat|cut|sort|uniq|xargs|tee|tr|basename|dirname)$";
    let escaped = snapshot_path.replace('\'', "'\\''");
    let rc_source = if has_rc { format!("source {} < /dev/null 2>/dev/null", quote_posix(&rc.to_string_lossy())) } else { "# No user config file to source".to_string() };
    let function_script = if is_zsh {
        format!(
            "\necho \"# Functions\" >> \"$SNAPSHOT_FILE\"\n# Force autoload all functions first\ntypeset -f > /dev/null 2>&1\n# Get user function names - filter system/private ones\ntypeset +f 2>/dev/null | grep -vE '^(_|__)' | grep -vE '{tools}' | while read func; do\n   typeset -f \"$func\" >> \"$SNAPSHOT_FILE\" 2>/dev/null\ndone\n"
        )
    } else {
        format!(
            "\necho \"# Functions\" >> \"$SNAPSHOT_FILE\"\n# Force autoload all functions first\ndeclare -f > /dev/null 2>&1\n# Get user function names - filter system/private ones\ndeclare -F 2>/dev/null | cut -d' ' -f3 | grep -vE '^(_|__)' | grep -vE '{tools}' | while read func; do\n   declare -f \"$func\" >> \"$SNAPSHOT_FILE\" 2>/dev/null\ndone\n"
        )
    };
    let options_script = if is_zsh {
        "\necho \"# Shell Options\" >> \"$SNAPSHOT_FILE\"\nsetopt 2>/dev/null | sed 's/^/setopt /' | head -n 1000 >> \"$SNAPSHOT_FILE\"\n".to_string()
    } else {
        "\necho \"# Shell Options\" >> \"$SNAPSHOT_FILE\"\nshopt -p 2>/dev/null | head -n 1000 >> \"$SNAPSHOT_FILE\"\nset -o 2>/dev/null | awk '$2 == \"on\" && $1 !~ /^(onecmd|monitor|restricted)$/ {print \"set -o \" $1}' | head -n 1000 >> \"$SNAPSHOT_FILE\"\necho \"shopt -s expand_aliases\" >> \"$SNAPSHOT_FILE\"\n".to_string()
    };
    format!(
        "\numask 077\nSNAPSHOT_FILE='{escaped}'\n\n# Source user's rc file if it exists\n{rc_source}\n\n# Create/clear the snapshot file\necho \"# Shell snapshot - generated by gjc agent\" >| \"$SNAPSHOT_FILE\"\n\n# Unalias everything first to avoid conflicts when sourced\necho \"unalias -a 2>/dev/null || true\" >> \"$SNAPSHOT_FILE\"\n\n{function_script}\n\n{options_script}\n\n# Export aliases (limit to 1000)\necho \"# Aliases\" >> \"$SNAPSHOT_FILE\"\n# Filter out winpty aliases on Windows to avoid \"stdin is not a tty\" errors\nif [[ \"$OSTYPE\" == \"msys\" ]] || [[ \"$OSTYPE\" == \"cygwin\" ]]; then\n   alias 2>/dev/null | grep -v \"='winpty \" | grep -vE '^alias ({tools})=' | sed 's/^alias //g' | sed 's/^/alias -- /' | head -n 1000 >> \"$SNAPSHOT_FILE\"\nelse\n   alias 2>/dev/null | grep -vE '^alias ({tools})=' | sed 's/^alias //g' | sed 's/^/alias -- /' | head -n 1000 >> \"$SNAPSHOT_FILE\"\nfi\n\n# Export PATH\necho \"export PATH='$PATH'\" >> \"$SNAPSHOT_FILE\"\n\n# Verify snapshot was created\nif [ ! -f \"$SNAPSHOT_FILE\" ]; then\n   echo \"Error: Snapshot file was not created\" >&2\n   exit 1\nfi\n"
    )
    .trim()
    .to_string()
}

fn owned_by_current_user(uid: u32) -> bool {
    // SAFETY: getuid(2)는 인자가 없고 실패하지 않는다.
    uid == unsafe { libc::getuid() }
}

/// 원본 `isTrustedSnapshot`: 일반 파일, 심볼릭 링크 아님, 내 소유, 그룹·기타 권한 없음.
fn is_trusted_snapshot(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink() && owned_by_current_user(m.uid()) && m.mode() & 0o077 == 0)
}

static SNAPSHOT_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);
static SNAPSHOTS: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
static SNAPSHOT_CREATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

extern "C" fn cleanup_snapshot_root() {
    if let Ok(mut root) = SNAPSHOT_ROOT.lock()
        && let Some(path) = root.take()
    {
        let _ = std::fs::remove_dir_all(path);
    }
}

fn snapshot_root() -> Result<PathBuf, std::io::Error> {
    let mut guard = SNAPSHOT_ROOT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(root) = guard.as_ref() {
        return Ok(root.clone());
    }
    let root = std::env::temp_dir().join(format!("{SNAPSHOT_ROOT_PREFIX}{}", crate::shell_worker::random_hex(6)));
    std::fs::DirBuilder::new().mode(0o700).create(&root)?;
    let meta = std::fs::symlink_metadata(&root)?;
    if !meta.is_dir() || meta.file_type().is_symlink() || !owned_by_current_user(meta.uid()) || meta.permissions().mode() & 0o777 != 0o700 {
        let _ = std::fs::remove_dir_all(&root);
        return Err(std::io::Error::other("Shell snapshot root is not owner-private"));
    }
    // SAFETY: `cleanup_snapshot_root`는 인자 없는 `extern "C"` 함수이고 프로세스 종료 때 한 번 불린다.
    unsafe {
        libc::atexit(cleanup_snapshot_root);
    }
    *guard = Some(root.clone());
    Ok(root)
}

async fn create_snapshot(shell: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let root = snapshot_root().ok()?;
    let shell_name = if shell.contains("zsh") {
        "zsh"
    } else if shell.contains("bash") {
        "bash"
    } else {
        "sh"
    };
    let snapshot_path = root.join(format!("snapshot-{shell_name}-{}.sh", crate::shell_worker::random_hex(16)));
    let keep = async {
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&snapshot_path).ok()?;
        std::fs::set_permissions(&snapshot_path, std::fs::Permissions::from_mode(0o600)).ok()?;
        let home = std::env::var("HOME").unwrap_or_default();
        let rc = rc_file(shell, &home);
        let script = snapshot_script(shell, &snapshot_path.to_string_lossy(), &rc, rc.exists());
        let mut command = tokio::process::Command::new(shell);
        command.arg("-c").arg(script).env_clear().stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
        for (k, v) in env {
            if k != "BASH_ENV" && k != "ENV" {
                command.env(k, v);
            }
        }
        let mut child = command.spawn().ok()?;
        let status = match tokio::time::timeout(SNAPSHOT_TIMEOUT, child.wait()).await {
            Ok(status) => status.ok()?,
            Err(_) => {
                let _ = child.kill().await;
                return None;
            }
        };
        (status.code() == Some(0) && is_trusted_snapshot(&snapshot_path)).then_some(())
    }
    .await
    .is_some();
    if keep {
        Some(snapshot_path)
    } else {
        let _ = std::fs::remove_file(&snapshot_path);
        None
    }
}

/// 원본 `getOrCreateSnapshot`: 셸마다 한 번 만들어 캐시한다. 만들지 못하면 `None`(스냅샷 없이 간다).
pub async fn get_or_create_snapshot(shell: &str, env: &BTreeMap<String, String>) -> Option<String> {
    let cache = SNAPSHOTS.get_or_init(|| Mutex::new(HashMap::new()));
    let _creating = SNAPSHOT_CREATE.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let cached = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(shell).cloned();
    if let Some(path) = cached {
        if is_trusted_snapshot(&path) {
            return Some(path.to_string_lossy().into_owned());
        }
        cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(shell);
    }
    let path = create_snapshot(shell, env).await?;
    cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(shell.to_string(), path.clone());
    Some(path.to_string_lossy().into_owned())
}

//! `ssh` 도구의 연결 관리. 원본 `ssh/connection-manager.ts`를 옮겼다: ControlMaster 연결, 원격 OS·셸 탐지와 디스크 캐시.
//!
//! # 원본과 다른 점
//! - 연결·호스트 정보 캐시는 프로세스 전역이 아니라 [`SshConn`] 하나가 쥔다(도구 하나에 하나).
//! - 제어 소켓·호스트 정보 폴더는 설정 뿌리 아래 `ssh-control`·`remote-host`다. XDG 리다이렉트(`getSshControlDir`의 `state`,
//!   `getRemoteHostDir`의 `data`)는 따르지 않는다.
//! - 종료 때 연결을 닫는 `postmortem` 훅은 없다. [`SshConn::close_all`]을 부르는 쪽이 닫는다(`ControlPersist=3600`이라 안 닫아도 한 시간 뒤 끝난다).
//! - `ssh`에 `projectSafeSpawnEnv()`를 주지 않고 현재 환경을 그대로 넘긴다.
//! - 경고·디버그 로그(`logger.warn`/`debug`)는 남기지 않는다.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::ssh_config::{SshHost, build_ssh_target, sanitize_host_name};

const HOST_INFO_VERSION: i64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    Macos,
    Unknown,
}

impl Os {
    fn as_str(self) -> &'static str {
        match self {
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::Macos => "macos",
            Os::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Cmd,
    Powershell,
    Bash,
    Zsh,
    Sh,
    Unknown,
}

impl Shell {
    pub fn as_str(self) -> &'static str {
        match self {
            Shell::Cmd => "cmd",
            Shell::Powershell => "powershell",
            Shell::Bash => "bash",
            Shell::Zsh => "zsh",
            Shell::Sh => "sh",
            Shell::Unknown => "unknown",
        }
    }
}

/// 원본 `SSHHostInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    pub version: i64,
    pub os: Os,
    pub shell: Shell,
    /// `"bash"` 또는 `"sh"`.
    pub compat_shell: Option<&'static str>,
    pub compat_enabled: bool,
}

impl HostInfo {
    fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("version".into(), json!(self.version));
        m.insert("os".into(), json!(self.os.as_str()));
        m.insert("shell".into(), json!(self.shell.as_str()));
        if let Some(c) = self.compat_shell {
            m.insert("compatShell".into(), json!(c));
        }
        m.insert("compatEnabled".into(), json!(self.compat_enabled));
        Value::Object(m)
    }
}

fn parse_os(v: Option<&Value>) -> Option<Os> {
    match v?.as_str()?.trim().to_lowercase().as_str() {
        "windows" => Some(Os::Windows),
        "linux" => Some(Os::Linux),
        "macos" | "darwin" => Some(Os::Macos),
        "unknown" => Some(Os::Unknown),
        _ => None,
    }
}

fn shell_from_text(lower: &str) -> Shell {
    if lower.contains("bash") {
        Shell::Bash
    } else if lower.contains("zsh") {
        Shell::Zsh
    } else if lower.contains("pwsh") || lower.contains("powershell") {
        Shell::Powershell
    } else if lower.contains("cmd.exe") || lower == "cmd" {
        Shell::Cmd
    } else if lower.ends_with("sh") || lower.contains("/sh") {
        Shell::Sh
    } else {
        Shell::Unknown
    }
}

fn parse_shell(v: Option<&Value>) -> Option<Shell> {
    let normalized = v?.as_str()?.trim().to_lowercase();
    if normalized.is_empty() {
        return Some(Shell::Unknown);
    }
    Some(shell_from_text(&normalized))
}

fn parse_host_info(v: &Value) -> Option<HostInfo> {
    let rec = v.as_object()?;
    let compat_shell = match rec.get("compatShell").and_then(Value::as_str) {
        Some("bash") => Some("bash"),
        Some("sh") => Some("sh"),
        _ => None,
    };
    Some(HostInfo {
        version: rec.get("version").and_then(Value::as_f64).map_or(0, |f| f as i64),
        os: parse_os(rec.get("os")).unwrap_or(Os::Unknown),
        shell: parse_shell(rec.get("shell")).unwrap_or(Shell::Unknown),
        compat_shell,
        compat_enabled: rec.get("compatEnabled").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// 원본 `applyCompatOverride`.
fn apply_compat_override(host: &SshHost, info: &HostInfo) -> HostInfo {
    let compat_shell = info.compat_shell.or(match (info.os, info.shell) {
        (Os::Windows, Shell::Bash) => Some("bash"),
        (Os::Windows, Shell::Sh) => Some("sh"),
        _ => None,
    });
    let compat_enabled = if host.compat == Some(false) { false } else { info.os == Os::Windows && compat_shell.is_some() };
    HostInfo { compat_shell, compat_enabled, ..info.clone() }
}

fn should_refresh(host: &SshHost, info: &HostInfo) -> bool {
    info.version != HOST_INFO_VERSION
        || info.os == Os::Unknown
        || (info.os != Os::Windows && info.compat_enabled)
        || (info.os == Os::Windows && info.compat_enabled && info.compat_shell.is_none())
        || (info.os == Os::Windows && info.compat_shell == Some("bash") && info.shell == Shell::Unknown)
        || (host.compat == Some(true) && info.os == Os::Windows && info.compat_shell.is_none())
}

struct Captured {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// 연결 관리자.
pub struct SshConn {
    control_dir: PathBuf,
    host_info_dir: PathBuf,
    active: Mutex<HashMap<String, SshHost>>,
    info_cache: Mutex<HashMap<String, HostInfo>>,
    /// 같은 호스트의 연결 시도를 한 번에 하나로 묶는다(원본 `pendingConnections`).
    gate: tokio::sync::Mutex<()>,
}

impl SshConn {
    /// `config_root`는 `~/.gjc`에 해당하는 폴더다.
    pub fn new(config_root: &Path) -> Self {
        Self {
            control_dir: config_root.join("ssh-control"),
            host_info_dir: config_root.join("remote-host"),
            active: Mutex::new(HashMap::new()),
            info_cache: Mutex::new(HashMap::new()),
            gate: tokio::sync::Mutex::new(()),
        }
    }

    fn control_path(&self) -> String {
        self.control_dir.join("%C.sock").to_string_lossy().into_owned()
    }

    fn host_info_path(&self, name: &str) -> PathBuf {
        self.host_info_dir.join(format!("{}.json", sanitize_host_name(name)))
    }

    fn common_args(&self, host: &SshHost) -> Vec<String> {
        let mut args: Vec<String> = vec!["-n".into(), "-o".into(), "ControlMaster=auto".into(), "-o".into(), format!("ControlPath={}", self.control_path()), "-o".into(), "ControlPersist=3600".into()];
        args.extend(["-o".into(), "BatchMode=yes".into(), "-o".into(), "StrictHostKeyChecking=accept-new".into()]);
        if let Some(port) = host.port {
            args.extend(["-p".into(), port.to_string()]);
        }
        if let Some(key) = &host.key_path {
            args.extend(["-i".into(), key.clone()]);
        }
        args
    }

    /// 원본 `buildRemoteCommand`(연결 관리자 쪽): ssh에 넘길 인자 전체.
    pub async fn build_remote_command(&self, host: &SshHost, command: &str) -> Result<Vec<String>, String> {
        validate_key_permissions(host.key_path.as_deref()).await?;
        let mut args = self.common_args(host);
        args.push(build_ssh_target(host.username.as_deref(), &host.host)?);
        args.push(command.to_string());
        Ok(args)
    }

    async fn run_ssh(&self, args: &[String]) -> Captured {
        let out = tokio::process::Command::new("ssh").args(args).stdin(Stdio::null()).output().await;
        match out {
            Ok(o) => Captured { code: o.status.code(), stdout: String::from_utf8_lossy(&o.stdout).trim().to_string(), stderr: String::from_utf8_lossy(&o.stderr).trim().to_string() },
            Err(e) => Captured { code: None, stdout: String::new(), stderr: e.to_string() },
        }
    }

    fn cached(&self, name: &str) -> Option<HostInfo> {
        self.info_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(name).cloned()
    }

    fn set_cached(&self, name: &str, info: HostInfo) {
        self.info_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(name.to_string(), info);
    }

    fn load_from_disk(&self, host: &SshHost) -> Option<HostInfo> {
        let raw = std::fs::read_to_string(self.host_info_path(&host.name)).ok()?;
        let parsed = parse_host_info(&serde_json::from_str::<Value>(&raw).ok()?)?;
        let resolved = apply_compat_override(host, &parsed);
        self.set_cached(&host.name, resolved.clone());
        Some(resolved)
    }

    fn persist(&self, host: &SshHost, info: &HostInfo) {
        let payload = HostInfo { version: HOST_INFO_VERSION, ..info.clone() };
        self.set_cached(&host.name, payload.clone());
        let path = self.host_info_path(&host.name);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = serde_json::to_string_pretty(&payload.to_json()).map(|s| std::fs::write(path, s));
    }

    /// 원본 `getHostInfoForHost`: 캐시와 디스크만 본다(연결하지 않는다).
    pub fn get_host_info_for_host(&self, host: &SshHost) -> Option<HostInfo> {
        if let Some(cached) = self.cached(&host.name) {
            let resolved = apply_compat_override(host, &cached);
            self.set_cached(&host.name, resolved.clone());
            return Some(resolved);
        }
        self.load_from_disk(host)
    }

    /// 원본 `ensureHostInfo`.
    pub async fn ensure_host_info(&self, host: &SshHost) -> Result<HostInfo, String> {
        if let Some(cached) = self.cached(&host.name) {
            let resolved = apply_compat_override(host, &cached);
            self.set_cached(&host.name, resolved.clone());
            if !should_refresh(host, &resolved) {
                return Ok(resolved);
            }
        }
        if let Some(from_disk) = self.load_from_disk(host)
            && !should_refresh(host, &from_disk)
        {
            return Ok(from_disk);
        }
        self.ensure_connection(host).await?;
        if let Some(current) = self.cached(&host.name)
            && !should_refresh(host, &current)
        {
            return Ok(current);
        }
        self.probe_host_info(host).await
    }

    /// 원본 `ensureConnection`.
    pub async fn ensure_connection(&self, host: &SshHost) -> Result<(), String> {
        let _guard = self.gate.lock().await;
        if which_ssh().is_none() {
            return Err("ssh binary not found on PATH".into());
        }
        let _ = std::fs::create_dir_all(&self.control_dir);
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&self.control_dir, std::fs::Permissions::from_mode(0o700));
        }
        validate_key_permissions(host.key_path.as_deref()).await?;
        let target = build_ssh_target(host.username.as_deref(), &host.host)?;
        let mut check_args: Vec<String> = vec!["-O".into(), "check".into()];
        check_args.extend(self.common_args(host));
        check_args.push(target.clone());
        if self.run_ssh(&check_args).await.code != Some(0) {
            let mut start_args: Vec<String> = vec!["-M".into(), "-N".into(), "-f".into()];
            start_args.extend(self.common_args(host));
            start_args.push(target.clone());
            let start = self.run_ssh(&start_args).await;
            if start.code != Some(0) {
                let detail = if start.stderr.is_empty() { String::new() } else { format!(": {}", start.stderr) };
                return Err(format!("Failed to start SSH master for {target}{detail}"));
            }
        }
        self.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(host.name.clone(), host.clone());
        if self.cached(&host.name).is_none() && self.load_from_disk(host).is_none() {
            self.probe_host_info_unlocked(host).await?;
        }
        Ok(())
    }

    async fn probe_host_info(&self, host: &SshHost) -> Result<HostInfo, String> {
        self.probe_host_info_unlocked(host).await
    }

    /// 원본 `probeHostInfo`.
    async fn probe_host_info_unlocked(&self, host: &SshHost) -> Result<HostInfo, String> {
        let command = "echo \"$OSTYPE|$SHELL|$BASH_VERSION\" 2>/dev/null || echo \"%OS%|%COMSPEC%|\"";
        let result = self.run_ssh(&self.build_remote_command(host, command).await?).await;
        if result.code != Some(0) && result.stdout.is_empty() {
            let fallback = HostInfo { version: HOST_INFO_VERSION, os: Os::Unknown, shell: Shell::Unknown, compat_shell: None, compat_enabled: false };
            self.set_cached(&host.name, fallback.clone());
            return Ok(fallback);
        }
        let text = if result.stdout.is_empty() { &result.stderr } else { &result.stdout };
        let output = text.split('\n').next().unwrap_or("").trim().to_string();
        let mut parts = output.splitn(4, '|');
        let (raw_os, raw_shell, raw_bash) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let (ostype, shell_raw, bash_version) = (raw_os.trim(), raw_shell.trim(), raw_bash.trim());
        let output_lower = output.to_lowercase();
        let (os_lower, shell_lower) = (ostype.to_lowercase(), shell_raw.to_lowercase());
        let unexpanded = output.contains("$OSTYPE") || output.contains("$SHELL") || output.contains("$BASH_VERSION");
        let windows_detected = output_lower.contains("windows_nt")
            || os_lower.contains("msys")
            || os_lower.contains("cygwin")
            || os_lower.contains("win32")
            || os_lower.contains("windows")
            || output.contains("%OS%")
            || output.contains("%COMSPEC%")
            || (unexpanded && (shell_lower.contains("cmd.exe") || shell_lower.contains("powershell")));
        let os = if windows_detected {
            Os::Windows
        } else if os_lower.contains("darwin") {
            Os::Macos
        } else if os_lower.contains("linux") || os_lower.contains("gnu") {
            Os::Linux
        } else {
            Os::Unknown
        };
        let mut shell = shell_from_text(&shell_lower);
        if shell == Shell::Unknown && os == Os::Windows && shell_lower.is_empty() {
            shell = Shell::Cmd;
        }
        let has_bash = !unexpanded && (!bash_version.is_empty() || shell == Shell::Bash);
        let mut compat_shell: Option<&'static str> = None;
        if os == Os::Windows && host.compat != Some(false) {
            let probe = self.run_ssh(&self.build_remote_command(host, "bash -lc \"echo PI_BASH_OK\"").await?).await;
            if probe.code == Some(0) && probe.stdout.contains("PI_BASH_OK") {
                compat_shell = Some("bash");
            } else {
                let probe = self.run_ssh(&self.build_remote_command(host, "sh -lc \"echo PI_SH_OK\"").await?).await;
                if probe.code == Some(0) && probe.stdout.contains("PI_SH_OK") {
                    compat_shell = Some("sh");
                }
            }
        } else if os == Os::Windows && has_bash {
            compat_shell = Some("bash");
        } else if os == Os::Windows && shell == Shell::Sh {
            compat_shell = Some("sh");
        }
        let compat_enabled = host.compat != Some(false) && os == Os::Windows && compat_shell.is_some();
        let info = apply_compat_override(host, &HostInfo { version: HOST_INFO_VERSION, os, shell, compat_shell, compat_enabled });
        self.set_cached(&host.name, info.clone());
        self.persist(host, &info);
        Ok(info)
    }

    /// 원본 `closeAllConnections`.
    pub async fn close_all(&self) {
        let hosts: Vec<SshHost> = self.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner).drain().map(|(_, h)| h).collect();
        for host in hosts {
            let Ok(target) = build_ssh_target(host.username.as_deref(), &host.host) else { continue };
            let mut args: Vec<String> = vec!["-O".into(), "exit".into()];
            args.extend(self.common_args(&host));
            args.push(target);
            self.run_ssh(&args).await;
        }
    }
}

fn which_ssh() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("ssh")).find(|p| p.is_file())
}

/// 원본 `validateKeyPermissions`.
async fn validate_key_permissions(key_path: Option<&str>) -> Result<(), String> {
    let Some(key) = key_path.filter(|k| !k.is_empty()) else { return Ok(()) };
    let meta = match tokio::fs::metadata(key).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("SSH key not found: {key}")),
        Err(e) => return Err(e.to_string()),
    };
    if !meta.is_file() {
        return Err(format!("SSH key is not a file: {key}"));
    }
    use std::os::unix::fs::PermissionsExt as _;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!("SSH key permissions must be 600 or stricter: {key}"));
    }
    Ok(())
}

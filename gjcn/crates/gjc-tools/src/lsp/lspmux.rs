//! lspmux 연동(원본 `lsp/lspmux.ts`): 설치돼 있고 돌고 있으면 지원 서버(`rust-analyzer`)를 lspmux 클라이언트로 감싼다.
//!
//! 원본의 `config.toml` 해석은 상태 글·명령 감싸기에 쓰이지 않아 옮기지 않았다.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::path_trust::is_project_controlled_path;

const CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
pub struct State {
    pub available: bool,
    pub running: bool,
    pub binary_path: Option<PathBuf>,
}

static CACHE: Mutex<Option<(Instant, PathBuf, State)>> = Mutex::new(None);

fn flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| matches!(v.trim().to_uppercase().as_str(), "1" | "Y" | "TRUE" | "YES" | "ON"))
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// 원본 `detectLspmux`.
pub async fn detect(cwd: &Path) -> State {
    let off = State { available: false, running: false, binary_path: None };
    if flag("GJC_DISABLE_LSPMUX") || flag("PI_DISABLE_LSPMUX") {
        return off;
    }
    if let Some((at, dir, state)) = CACHE.lock().expect("락").as_ref()
        && dir == cwd
        && at.elapsed() < CACHE_TTL
    {
        return state.clone();
    }
    let binary = which("lspmux").filter(|p| !is_project_controlled_path(p, cwd)).and_then(|p| std::fs::canonicalize(p).ok());
    let state = match binary {
        None => off,
        Some(path) => {
            let running = check_running(&path).await;
            State { available: true, running, binary_path: Some(path) }
        }
    };
    *CACHE.lock().expect("락") = Some((Instant::now(), cwd.to_path_buf(), state.clone()));
    state
}

async fn check_running(binary: &Path) -> bool {
    let Ok(mut child) = tokio::process::Command::new(binary)
        .arg("status")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

/// 원본 `isLspmuxSupported`.
pub fn is_supported(command: &str) -> bool {
    command.rsplit('/').next().unwrap_or(command) == "rust-analyzer"
}

/// 원본 `getLspmuxCommand`: (명령, 인자, 추가 환경).
pub async fn get_command(command: &str, args: &[String], cwd: &Path) -> (String, Vec<String>, Vec<(String, String)>) {
    let state = detect(cwd).await;
    let (true, true, Some(bin)) = (state.available, state.running, state.binary_path) else { return (command.to_string(), args.to_vec(), Vec::new()) };
    let bin = bin.to_string_lossy().into_owned();
    if command == "rust-analyzer" && args.is_empty() {
        return (bin, Vec::new(), Vec::new());
    }
    let mut out = vec!["client".to_string()];
    if !args.is_empty() {
        out.push("--".to_string());
        out.extend(args.iter().cloned());
    }
    (bin, out, vec![("LSPMUX_SERVER".to_string(), command.to_string())])
}

//! 파이썬 실행 환경 해석(원본 `eval/py/runtime.ts`, `eval/py/env.ts`): 환경 변수 걸러내기, venv 찾기, 해석기 경로, 가용성 점검.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ALLOWLIST: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "TMPDIR", "TEMP", "TMP", "XDG_CACHE_HOME", "XDG_CONFIG_HOME",
    "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "SSH_AUTH_SOCK", "SSH_AGENT_PID", "CONDA_PREFIX", "CONDA_DEFAULT_ENV", "VIRTUAL_ENV", "PYTHONPATH", "LD_LIBRARY_PATH",
];
const DENYLIST: &[&str] = &[
    "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GOOGLE_API_KEY", "GEMINI_API_KEY", "OPENROUTER_API_KEY", "PERPLEXITY_API_KEY", "PERPLEXITY_COOKIES", "EXA_API_KEY", "AZURE_OPENAI_API_KEY", "MISTRAL_API_KEY",
];
const ALLOW_PREFIXES: &[&str] = &["LC_", "XDG_", "PI_"];
/// 원본은 프로젝트가 선언한 도구 다리 환경 이름을 걸러낸다(`PROJECT_TOOL_BRIDGE_ENV_NAMES`). 커널이 저장소의 서버로 도구 호출을 보내지 못하게 하려는 것이라,
/// 이 재구현은 도구 다리 이름 셋을 출처와 상관없이 모두 뺀다(실제 다리 값은 걸러낸 뒤에 넣는다).
const BRIDGE_NAMES: &[&str] = &["PI_TOOL_BRIDGE_URL", "PI_TOOL_BRIDGE_CAPABILITY", "PI_TOOL_BRIDGE_SESSION"];

/// 원본 `filterEnv`.
pub fn filter_env(env: impl IntoIterator<Item = (String, String)>) -> BTreeMap<String, String> {
    env.into_iter()
        .filter(|(k, _)| !DENYLIST.contains(&k.as_str()) && !BRIDGE_NAMES.contains(&k.as_str()))
        .filter(|(k, _)| ALLOWLIST.contains(&k.as_str()) || ALLOW_PREFIXES.iter().any(|p| k.starts_with(p)))
        .collect()
}

/// 원본 `isTruthyPythonFlag`.
pub fn is_truthy_flag(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on" | "y"))
}

/// 원본 `resolvePythonSkipCheck`: `GJC_PYTHON_SKIP_CHECK` 또는 `PI_PYTHON_SKIP_CHECK`.
pub fn skip_check() -> bool {
    is_truthy_flag(std::env::var("GJC_PYTHON_SKIP_CHECK").ok().as_deref()) || is_truthy_flag(std::env::var("PI_PYTHON_SKIP_CHECK").ok().as_deref())
}

pub struct PythonRuntime {
    pub python_path: PathBuf,
    pub env: BTreeMap<String, String>,
}

fn which(name: &str, path: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    path?.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join(name)).find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn venv_python(venv: &Path) -> (PathBuf, PathBuf) {
    let bin = venv.join("bin");
    (bin.join("python"), bin)
}

/// 작업 폴더의 `.venv`·`venv`는 저장소 내용이다: 진짜 venv(`pyvenv.cfg`)이고 해석기가 프로젝트 밖으로 풀릴 때만 쓴다(원본 `isAutoDetectedWorkspaceVenv`).
fn is_auto_detected_venv(candidate: &Path, cwd: &Path) -> bool {
    if !candidate.join("pyvenv.cfg").is_file() {
        return false;
    }
    let Ok(python) = std::fs::canonicalize(venv_python(candidate).0) else { return false };
    let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if python.starts_with(&canonical_cwd) {
        return false;
    }
    !crate::path_trust::is_project_controlled_path(&python, cwd)
}

fn resolve_venv(cwd: &Path, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("VIRTUAL_ENV").filter(|v| !v.is_empty()) {
        return Some(v.into());
    }
    if let Some(v) = std::env::var_os("CONDA_PREFIX").filter(|v| !v.is_empty()) {
        return Some(v.into());
    }
    let _ = env;
    [cwd.join(".venv"), cwd.join("venv")].into_iter().find(|c| is_auto_detected_venv(c, cwd))
}

fn from_venv(venv: &Path, python: PathBuf, bin: &Path, mut env: BTreeMap<String, String>) -> PythonRuntime {
    env.insert("VIRTUAL_ENV".into(), venv.to_string_lossy().into_owned());
    let path = match env.get("PATH") {
        Some(p) if !p.is_empty() => format!("{}:{p}", bin.display()),
        _ => bin.display().to_string(),
    };
    env.insert("PATH".into(), path);
    PythonRuntime { python_path: python, env }
}

/// 원본 `resolvePythonRuntime`(기본 옵션: 관리형 작업 폴더 venv 없음). `managed_env`는 `~/.gjc/python-env`.
pub fn resolve_runtime(cwd: &Path, base_env: BTreeMap<String, String>, managed_env: &Path) -> Result<PythonRuntime, String> {
    let venv = base_env.get("VIRTUAL_ENV").map(PathBuf::from).or_else(|| resolve_venv(cwd, &base_env));
    if let Some(venv) = venv {
        let (python, bin) = venv_python(&venv);
        if python.exists() {
            return Ok(from_venv(&venv, python, &bin, base_env));
        }
    }
    let (python, bin) = venv_python(managed_env);
    if python.exists() {
        return Ok(from_venv(managed_env, python, &bin, base_env));
    }
    // 원본 `$which("python") ?? $which("python3")`는 호스트 프로세스의 PATH를 본다.
    let path = std::env::var("PATH").ok();
    let python_path = which("python", path.as_deref()).or_else(|| which("python3", path.as_deref())).ok_or("Python executable not found on PATH")?;
    Ok(PythonRuntime { python_path, env: base_env })
}

/// 원본 `checkPythonKernelAvailability`: 해석기를 풀고 `python -c "import sys;sys.exit(0)"`을 돌려 본다.
pub async fn check_availability(cwd: &Path, managed_env: &Path) -> Result<PythonRuntime, String> {
    let base = filter_env(std::env::vars());
    let runtime = resolve_runtime(cwd, base, managed_env)?;
    let status = tokio::process::Command::new(&runtime.python_path)
        .args(["-c", "import sys;sys.exit(0)"])
        .current_dir(cwd)
        .env_clear()
        .envs(&runtime.env)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(runtime)
    } else {
        Err(format!("Python interpreter at {} returned exit code {}", runtime.python_path.display(), status.code().map_or("null".to_string(), |c| c.to_string())))
    }
}

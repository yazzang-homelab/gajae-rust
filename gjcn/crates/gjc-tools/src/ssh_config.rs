//! `ssh` 도구의 호스트 탐색. 원본 `discovery/ssh.ts`·`capability/ssh.ts`·`ssh/utils.ts`를 옮겼다.
//!
//! 읽는 파일은 `<cwd>/.gjc/ssh.json`(프로젝트), `<agentDir>/ssh.json`(사용자), `<cwd>/ssh.json`, `<cwd>/.ssh.json`(프로젝트) 순이다.
//! 같은 이름은 먼저 읽은 것이 이기고, 목록은 이름순이다(원본 `loadHosts`).
//!
//! # 원본과 다른 점
//! - 프로젝트 파일의 포함 검사(`getReadOptions`의 `containmentRoot`)는 `repoRoot ?? cwd`가 경계다. 여기서는 git 루트를 찾지 않고
//!   `cwd`를 경계로 삼아, 심볼릭 링크를 풀어 `cwd` 밖이 되는 프로젝트 파일을 건너뛴다.
//! - 격리 홈(`isolatedHome`) 모드와 경고 목록(`warnings`)은 다루지 않는다(도구가 경고를 쓰지 않는다).
//! - 정렬은 JS 기본 `sort()`(UTF-16 코드 단위 순)와 달리 UTF-8 바이트 순이다. BMP 밖 글자가 섞인 이름에서만 달라진다.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// 원본 `SSHHost`(출처 메타 제외).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHost {
    pub name: String,
    pub host: String,
    pub username: Option<String>,
    pub port: Option<u16>,
    pub key_path: Option<String>,
    pub description: Option<String>,
    pub compat: Option<bool>,
}

/// 원본 `validateSshDestination`.
pub fn validate_ssh_destination(username: Option<&str>, host: &str) -> Option<&'static str> {
    if host.starts_with('-') || username.is_some_and(|u| u.starts_with('-')) {
        return Some("username and host must not begin with '-'");
    }
    let bad = |s: &str| s.contains(['\0', '\r', '\n']);
    if bad(host) || username.is_some_and(bad) {
        return Some("username and host must not contain NUL or line breaks");
    }
    None
}

/// 원본 `buildSshTarget`.
pub fn build_ssh_target(username: Option<&str>, host: &str) -> Result<String, String> {
    if let Some(err) = validate_ssh_destination(username, host) {
        return Err(format!("Invalid SSH destination: {err}"));
    }
    Ok(match username.filter(|u| !u.is_empty()) {
        Some(u) => format!("{u}@{host}"),
        None => host.to_string(),
    })
}

/// 원본 `sanitizeHostName`.
pub fn sanitize_host_name(name: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    if out.is_empty() { "remote".to_string() } else { out }
}

/// 원본 `SENSITIVE_ENV_NAME = /key|secret|token|pass|auth|credential|cookie|dsn|url$/i`.
fn is_sensitive_env_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["key", "secret", "token", "pass", "auth", "credential", "cookie", "dsn"].iter().any(|w| lower.contains(w)) || lower.ends_with("url")
}

/// 원본 `expandEnvVars`: `${VAR}`·`${VAR:-기본값}`.
fn expand_env_vars(value: &str, skip_sensitive: bool) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        // 정규식 `\$\{([^}:]+)(?::-([^}]*))?\}`
        let Some(close) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let body = &after[..close];
        let (name, default) = match body.find(':') {
            Some(c) if c > 0 => match body[c..].strip_prefix(":-") {
                Some(d) => (&body[..c], Some(d)),
                None => {
                    // `:` 뒤가 `-`가 아니면 정규식이 맞지 않는다.
                    out.push_str("${");
                    rest = after;
                    continue;
                }
            },
            Some(_) => {
                out.push_str("${");
                rest = after;
                continue;
            }
            None => (body, None),
        };
        if name.is_empty() {
            out.push_str("${");
            rest = after;
            continue;
        }
        let replaced = if skip_sensitive && is_sensitive_env_name(name) {
            default.map_or_else(|| format!("${{{name}}}"), str::to_string)
        } else if let Ok(v) = std::env::var(name) {
            v
        } else if let Some(d) = default {
            d.to_string()
        } else {
            format!("${{{name}}}")
        };
        out.push_str(&replaced);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// 원본 `expandEnvVarsDeep`(값만 바꾸고 키는 그대로).
fn expand_env_deep(v: Value, skip_sensitive: bool) -> Value {
    match v {
        Value::String(s) => Value::String(expand_env_vars(&s, skip_sensitive)),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| expand_env_deep(x, skip_sensitive)).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, x)| (k, expand_env_deep(x, skip_sensitive))).collect()),
        other => other,
    }
}

fn parse_port(v: Option<&Value>) -> Option<u16> {
    let port = match v? {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.fract() != 0.0 || !(1.0..=65535.0).contains(&f) { return None }
            f as u16
        }
        Value::String(s) => {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) { return None }
            let n: u64 = s.parse().ok()?;
            u16::try_from(n).ok().filter(|p| *p >= 1)?
        }
        _ => return None,
    };
    Some(port)
}

fn parse_compat(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// 원본 `expandTilde`.
fn expand_tilde(p: &str, home: &Path) -> String {
    if p == "~" {
        return home.to_string_lossy().into_owned();
    }
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest).to_string_lossy().into_owned(),
        None => p.to_string(),
    }
}

fn normalize_host(name: &str, raw: &serde_json::Map<String, Value>, home: &Path) -> Option<SshHost> {
    let host = raw.get("host").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    let username = raw.get("username").and_then(Value::as_str);
    if validate_ssh_destination(username, host).is_some() {
        return None;
    }
    let key = raw.get("keyPath").or_else(|| raw.get("key")).and_then(Value::as_str).filter(|k| !k.is_empty());
    Some(SshHost {
        name: name.to_string(),
        host: host.to_string(),
        username: username.map(str::to_string),
        port: parse_port(raw.get("port")),
        key_path: key.map(|k| expand_tilde(k, home)),
        description: raw.get("description").and_then(Value::as_str).map(str::to_string),
        compat: parse_compat(raw.get("compat")),
    })
}

fn load_file(path: &Path, project_root: Option<&Path>, home: &Path) -> Vec<SshHost> {
    if let Some(root) = project_root {
        let (Ok(real), Ok(real_root)) = (std::fs::canonicalize(path), std::fs::canonicalize(root)) else { return Vec::new() };
        if !real.starts_with(&real_root) {
            return Vec::new();
        }
    }
    let Ok(content) = std::fs::read_to_string(path) else { return Vec::new() };
    let Ok(parsed) = serde_json::from_str::<Value>(&content) else { return Vec::new() };
    if parsed.is_null() {
        return Vec::new();
    }
    let config = expand_env_deep(parsed, project_root.is_some());
    let Some(hosts) = config.get("hosts").and_then(Value::as_object) else { return Vec::new() };
    let mut items = Vec::new();
    for (name, raw) in hosts {
        if name.trim().is_empty() {
            continue;
        }
        let Some(raw) = raw.as_object() else { continue };
        if let Some(host) = normalize_host(name, raw, home) {
            items.push(host);
        }
    }
    items
}

/// 원본 `loadCapability("ssh")`의 항목: 읽은 순서대로, 같은 이름은 먼저 읽은 것만, 읽은 파일 경로(`_source.path`)를 곁들인다.
pub fn load_hosts_with_source(cwd: &Path, agent_dir: &Path, home: &Path) -> Vec<(SshHost, PathBuf)> {
    let candidates: [(PathBuf, bool); 4] = [
        (cwd.join(".gjc").join("ssh.json"), true),
        (agent_dir.join("ssh.json"), false),
        (cwd.join("ssh.json"), true),
        (cwd.join(".ssh.json"), true),
    ];
    let mut seen: Vec<&PathBuf> = Vec::new();
    let mut out: Vec<(SshHost, PathBuf)> = Vec::new();
    for (path, project) in &candidates {
        if seen.contains(&path) {
            continue;
        }
        seen.push(path);
        for host in load_file(path, project.then_some(cwd), home) {
            if !out.iter().any(|(h, _)| h.name == host.name) {
                out.push((host, path.clone()));
            }
        }
    }
    out
}

/// 원본 `loadHosts`: `(이름순 목록, 이름→호스트)`.
pub fn load_hosts(cwd: &Path, agent_dir: &Path, home: &Path) -> (Vec<String>, BTreeMap<String, SshHost>) {
    let by_name: BTreeMap<String, SshHost> = load_hosts_with_source(cwd, agent_dir, home).into_iter().map(|(h, _)| (h.name.clone(), h)).collect();
    (by_name.keys().cloned().collect(), by_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 환경변수는_기본값과_민감한_이름_규칙을_따른다() {
        // SAFETY: 이 시험만 쓰는 고유한 이름이다.
        unsafe { std::env::set_var("GJC_SSH_TEST_HOST", "10.1.1.1") };
        assert_eq!(expand_env_vars("${GJC_SSH_TEST_HOST}:${GJC_SSH_NOPE:-22}", false), "10.1.1.1:22");
        assert_eq!(expand_env_vars("${GJC_SSH_NOPE}", false), "${GJC_SSH_NOPE}");
        // 프로젝트 파일은 민감한 이름을 환경에서 읽지 않고 기본값만 쓴다.
        assert_eq!(expand_env_vars("${GJC_SSH_TEST_TOKEN:-d}", true), "d");
        assert_eq!(expand_env_vars("${GJC_SSH_TEST_TOKEN}", true), "${GJC_SSH_TEST_TOKEN}");
        assert_eq!(expand_env_vars("a${b", false), "a${b");
    }

    #[test]
    fn 호스트는_먼저_읽은_것이_이기고_이름순이며_잘못된_항목은_건너뛴다() {
        let d = tempfile::tempdir().unwrap();
        let (cwd, agent) = (d.path().join("w"), d.path().join("agent"));
        std::fs::create_dir_all(cwd.join(".gjc")).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(cwd.join(".gjc/ssh.json"), r#"{"hosts":{"b":{"host":"1.1.1.1","port":"2222","compat":"yes","key":"~/k"},"bad":{"host":"-x"},"p":{"host":"h","port":70000}}}"#).unwrap();
        std::fs::write(agent.join("ssh.json"), r#"{"hosts":{"b":{"host":"2.2.2.2"},"a":{"host":"3.3.3.3","username":"u"}}}"#).unwrap();
        std::fs::write(cwd.join("ssh.json"), "not json").unwrap();
        let (names, hosts) = load_hosts(&cwd, &agent, d.path());
        assert_eq!(names, ["a", "b", "p"]);
        assert_eq!(hosts["b"].host, "1.1.1.1");
        assert_eq!(hosts["b"].port, Some(2222));
        assert_eq!(hosts["b"].compat, Some(true));
        assert_eq!(hosts["b"].key_path.as_deref(), Some(d.path().join("k").to_str().unwrap()));
        assert_eq!(hosts["p"].port, None);
        assert_eq!(hosts["a"].username.as_deref(), Some("u"));
    }

    #[test]
    fn 목적지_검증과_이름_정리() {
        assert_eq!(build_ssh_target(Some("u"), "h").unwrap(), "u@h");
        assert_eq!(build_ssh_target(None, "h").unwrap(), "h");
        assert_eq!(build_ssh_target(None, "-h").unwrap_err(), "Invalid SSH destination: username and host must not begin with '-'");
        assert_eq!(build_ssh_target(None, "h\n").unwrap_err(), "Invalid SSH destination: username and host must not contain NUL or line breaks");
        assert_eq!(sanitize_host_name("a b/c"), "a_b_c");
        assert_eq!(sanitize_host_name(""), "remote");
    }
}

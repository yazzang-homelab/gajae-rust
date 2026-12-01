//! recipe 도구의 작업 실행기 탐지: just·pkg(package.json)·cargo·make·task(원본 `tools/recipe/runners/*.ts`).
//!
//! # 미구현
//! - pkg 작업 공간 패턴은 `Bun.Glob` 전체가 아니라 `*`·`**`·`?`·`[..]`·`{a,b}`를 풀이하는 `globset` 부분 집합이다(`.`으로 시작하는 항목은 건너뛴다).

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::Value;
use tokio::process::Command;

/// 원본 `RunnerTask`.
#[derive(Debug, Clone, Default)]
pub struct RunnerTask {
    pub name: String,
    pub doc: Option<String>,
    pub parameters: Vec<String>,
    pub command_prefix: Option<String>,
    pub command_name: Option<String>,
    pub cwd: Option<String>,
}

/// 원본 `DetectedRunner`.
#[derive(Debug, Clone)]
pub struct DetectedRunner {
    pub id: &'static str,
    pub label: &'static str,
    pub command_prefix: String,
    pub tasks: Vec<RunnerTask>,
}

/// 원본 `$which`: `PATH`에서 실행 가능한 파일을 찾는다.
pub fn which(name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| std::fs::metadata(dir.join(name)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    })
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn capture(cwd: &Path, program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 원본 `RUNNERS` 차례(`just, pkg, cargo, make, task`)로 탐지해 작업이 있는 것만 남긴다.
pub async fn detect_all(cwd: &Path) -> Vec<DetectedRunner> {
    let (just, pkg, cargo, make, task) = tokio::join!(detect_just(cwd), async { detect_pkg(cwd) }, detect_cargo(cwd), async { detect_make(cwd) }, detect_task(cwd));
    [just, pkg, cargo, make, task].into_iter().flatten().filter(|r| !r.tasks.is_empty()).collect()
}

async fn detect_just(cwd: &Path) -> Option<DetectedRunner> {
    if !which("just") || !["justfile", "Justfile", ".justfile"].iter().any(|n| is_file(&cwd.join(n))) {
        return None;
    }
    let dump: Value = serde_json::from_str(&capture(cwd, "just", &["--dump", "--dump-format=json"]).await?).ok()?;
    let mut tasks = Vec::new();
    for recipe in dump.get("recipes").and_then(Value::as_object)?.values() {
        let Some(name) = recipe.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
        if recipe.get("private").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let parameters = recipe
            .get("parameters")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|p| p.get("name").and_then(Value::as_str)).filter(|n| !n.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        let doc = recipe.get("doc").and_then(Value::as_str).filter(|d| !d.is_empty()).map(str::to_string);
        tasks.push(RunnerTask { name: name.to_string(), doc, parameters, ..Default::default() });
    }
    Some(DetectedRunner { id: "just", label: "Just", command_prefix: "just".into(), tasks })
}

fn detect_make(cwd: &Path) -> Option<DetectedRunner> {
    if !which("make") {
        return None;
    }
    let makefile = ["Makefile", "makefile", "GNUmakefile"].iter().map(|n| cwd.join(n)).find(|p| is_file(p))?;
    let tasks = parse_make_targets(&String::from_utf8_lossy(&std::fs::read(makefile).ok()?));
    Some(DetectedRunner { id: "make", label: "Make", command_prefix: "make".into(), tasks })
}

struct MakeTarget {
    name: String,
    doc: Option<String>,
    phony: bool,
}

/// 원본 `parseMakeTargets`.
pub fn parse_make_targets(text: &str) -> Vec<RunnerTask> {
    // 원본 `TARGET_PATTERN`·`PHONY_PATTERN`: JS의 `.`는 `\r`도 받지 않으므로 CRLF 줄은 맞지 않는다. 문서는 뒤에 글자가 있는 첫 `##` 뒤다.
    let target = regex::Regex::new(r"^([A-Za-z_][A-Za-z0-9_-]*)\s*:([^=\n\r\u2028\u2029][^\n\r\u2028\u2029]*|)$").unwrap();
    let phony_re = regex::Regex::new(r"^\.PHONY\s*:\s*([^\n\r\u2028\u2029]*)$").unwrap();
    let name_re = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_-]*$").unwrap();
    let mut targets: Vec<MakeTarget> = Vec::new();
    let mut phony_targets: Vec<String> = Vec::new();
    for line in text.split('\n') {
        if let Some(c) = phony_re.captures(line) {
            for t in c[1].split_whitespace().map(str::trim).filter(|t| name_re.is_match(t)) {
                if !phony_targets.iter().any(|p| p == t) {
                    phony_targets.push(t.to_string());
                }
            }
        }
        let Some(c) = target.captures(line) else { continue };
        let name = &c[1];
        if name == ".PHONY" || is_variable_assignment(line, name) || targets.iter().any(|t| t.name == name) {
            continue;
        }
        // `:` 바로 뒤가 `=`이 아닌지 정확히 가린다(`:=`은 변수 대입).
        let rest = &c[2];
        let doc = rest.find("##").map(|i| rest[i + 2..].trim()).filter(|d| !d.is_empty()).map(str::to_string);
        targets.push(MakeTarget { name: name.to_string(), doc, phony: false });
    }
    for phony in &phony_targets {
        match targets.iter_mut().find(|t| &t.name == phony) {
            Some(existing) => existing.phony = true,
            None => targets.push(MakeTarget { name: phony.clone(), doc: None, phony: true }),
        }
    }
    let has_phony = !phony_targets.is_empty();
    targets
        .into_iter()
        .filter_map(|t| {
            if !has_phony || t.phony {
                return Some(RunnerTask { name: t.name, doc: t.doc, ..Default::default() });
            }
            let doc = t.doc?;
            Some(RunnerTask { name: t.name, doc: Some(format!("{doc} (file target)")), ..Default::default() })
        })
        .collect()
}

fn is_variable_assignment(line: &str, name: &str) -> bool {
    regex::Regex::new(&format!(r"^\s*{}\s*[:?+]?=", regex::escape(name))).is_ok_and(|re| re.is_match(line))
}

async fn detect_task(cwd: &Path) -> Option<DetectedRunner> {
    if !which("task") || !["Taskfile.yml", "Taskfile.yaml"].iter().any(|n| is_file(&cwd.join(n))) {
        return None;
    }
    let list: Value = serde_json::from_str(&capture(cwd, "task", &["--list-all", "--json"]).await?).ok()?;
    let nonempty = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let tasks: Vec<RunnerTask> = list
        .get("tasks")?
        .as_array()?
        .iter()
        .filter_map(|t| {
            let name = nonempty(t.get("name"))?;
            Some(RunnerTask { name, doc: nonempty(t.get("desc")).or_else(|| nonempty(t.get("summary"))), ..Default::default() })
        })
        .collect();
    if tasks.is_empty() { None } else { Some(DetectedRunner { id: "task", label: "Task", command_prefix: "task".into(), tasks }) }
}

async fn detect_cargo(cwd: &Path) -> Option<DetectedRunner> {
    if !which("cargo") || !is_file(&cwd.join("Cargo.toml")) {
        return None;
    }
    let metadata: Value = serde_json::from_str(&capture(cwd, "cargo", &["metadata", "--no-deps", "--format-version=1"]).await?).ok()?;
    let tasks = tasks_from_cargo_metadata(&metadata);
    Some(DetectedRunner { id: "cargo", label: "Cargo", command_prefix: "cargo".into(), tasks })
}

/// 원본 `tasksFromCargoMetadata`.
pub fn tasks_from_cargo_metadata(metadata: &Value) -> Vec<RunnerTask> {
    let members: Vec<&str> = metadata.get("workspace_members").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let all: Vec<&Value> = metadata.get("packages").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    let in_workspace: Vec<&Value> = all.iter().copied().filter(|p| p.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty() && members.contains(&id))).collect();
    let packages = if in_workspace.is_empty() { all } else { in_workspace };
    let is_workspace = packages.len() > 1;
    let mut tasks: Vec<RunnerTask> = Vec::new();
    for pkg in packages {
        let Some(pkg_name) = pkg.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
        for target in pkg.get("targets").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            let Some(target_name) = target.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            let kinds: Vec<&str> = target.get("kind").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let Some(kind) = ["bin", "example", "test"].into_iter().find(|k| kinds.contains(k)) else { continue };
            let name = if is_workspace { format!("{pkg_name}/{kind}/{target_name}") } else { format!("{kind}/{target_name}") };
            if tasks.iter().any(|t| t.name == name) {
                continue;
            }
            let flag = format!("--package {}", shell_quote(pkg_name));
            let prefix = match kind {
                "bin" => format!("cargo run {flag} --bin"),
                "example" => format!("cargo run {flag} --example"),
                _ => format!("cargo test {flag} --test"),
            };
            tasks.push(RunnerTask {
                name,
                doc: Some(format!("{pkg_name} {kind} target {target_name}")),
                command_prefix: Some(prefix),
                command_name: Some(shell_quote(target_name)),
                ..Default::default()
            });
        }
    }
    tasks
}

fn resolve_package_runner(cwd: &Path) -> &'static str {
    let has = |n: &str| is_file(&cwd.join(n));
    if has("bun.lock") || has("bun.lockb") {
        "bun run"
    } else if has("pnpm-lock.yaml") {
        "pnpm run"
    } else if has("yarn.lock") {
        "yarn"
    } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
        "npm run"
    } else if which("bun") {
        "bun run"
    } else {
        "npm run"
    }
}

struct PackageInfo {
    name: Option<String>,
    scripts: Vec<String>,
    workspaces: Vec<String>,
}

fn read_package_json(path: &Path) -> Option<PackageInfo> {
    let pkg: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let obj = pkg.as_object()?;
    let scripts = obj
        .get("scripts")
        .and_then(Value::as_object)
        .map(|s| s.iter().filter(|(k, v)| v.is_string() && !k.is_empty()).map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    let name = obj.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string);
    let strings = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>());
    let workspaces = match obj.get("workspaces") {
        Some(w @ Value::Array(_)) => strings(w).unwrap_or_default(),
        Some(Value::Object(o)) => o.get("packages").and_then(strings).unwrap_or_default(),
        _ => Vec::new(),
    };
    Some(PackageInfo { name, scripts, workspaces })
}

fn normalize_workspace_pattern(pattern: &str) -> String {
    let (negated, body) = match pattern.strip_prefix('!') {
        Some(b) => (true, b),
        None => (false, pattern),
    };
    let body = if body.ends_with("package.json") { body.to_string() } else { format!("{}/package.json", body.trim_end_matches('/')) };
    if negated { format!("!{body}") } else { body }
}

/// 작업 공간 `package.json`을 모은다(원본 `findWorkspacePackageJsons`): 포함 패턴 − 제외 패턴 − 루트 `package.json`, `localeCompare` 차례.
fn find_workspace_package_jsons(cwd: &Path, patterns: &[String]) -> Vec<String> {
    let build = |pats: Vec<String>| -> Vec<globset::GlobMatcher> {
        pats.iter().filter_map(|p| globset::GlobBuilder::new(p).literal_separator(true).build().ok()).map(|g| g.compile_matcher()).collect()
    };
    let include = build(patterns.iter().filter(|p| !p.starts_with('!')).map(|p| normalize_workspace_pattern(p)).collect());
    let exclude = build(patterns.iter().filter(|p| p.starts_with('!')).map(|p| normalize_workspace_pattern(p)[1..].to_string()).collect());
    let mut files: Vec<String> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(cwd.join(&rel)) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = rel.join(&name);
            let Ok(meta) = std::fs::metadata(entry.path()) else { continue };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let text = path.to_string_lossy().into_owned();
                if text != "package.json" && include.iter().any(|m| m.is_match(&text)) && !exclude.iter().any(|m| m.is_match(&text)) {
                    files.push(text);
                }
            }
        }
    }
    files.sort_by(|a, b| locale_compare(a, b));
    files.dedup();
    files
}

/// 원본 `localeCompare`(ICU 루트 정렬)의 ASCII 부분: 구두점 < 숫자 < 글자, 글자는 대소문자를 무시하고 비교한 뒤 소문자가 먼저.
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    let primary = |c: char| -> (u8, u32) {
        if c.is_whitespace() {
            (0, u32::from(c))
        } else if let Some(i) = PUNCT.find(c) {
            (1, i as u32)
        } else if c.is_ascii_digit() {
            (2, u32::from(c))
        } else if c.is_alphabetic() {
            (3, u32::from(c.to_lowercase().next().unwrap_or(c)))
        } else {
            (4, u32::from(c))
        }
    };
    let ka: Vec<_> = a.chars().map(primary).collect();
    let kb: Vec<_> = b.chars().map(primary).collect();
    ka.cmp(&kb).then_with(|| {
        // 같은 글자 다음 차례: 소문자가 대문자보다 앞선다.
        for (x, y) in a.chars().zip(b.chars()) {
            if x != y {
                return if x.is_lowercase() { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
            }
        }
        std::cmp::Ordering::Equal
    })
}

fn package_tasks(pkg: &PackageInfo, package_dir: &str, namespaced: bool) -> Vec<RunnerTask> {
    pkg.scripts
        .iter()
        .map(|script| RunnerTask {
            name: if namespaced { format!("{}/{script}", pkg.name.as_deref().unwrap_or(package_dir)) } else { script.clone() },
            doc: namespaced.then(|| package_dir.to_string()),
            parameters: Vec::new(),
            cwd: namespaced.then(|| package_dir.to_string()),
            command_name: Some(shell_quote(script)),
            command_prefix: None,
        })
        .collect()
}

fn detect_pkg(cwd: &Path) -> Option<DetectedRunner> {
    let root = read_package_json(&cwd.join("package.json"))?;
    let workspace_jsons = find_workspace_package_jsons(cwd, &root.workspaces);
    let mut tasks: Vec<RunnerTask> = Vec::new();
    if !root.scripts.is_empty() {
        tasks.extend(package_tasks(&root, ".", false));
    }
    for rel in &workspace_jsons {
        let Some(pkg) = read_package_json(&cwd.join(rel)) else { continue };
        if pkg.scripts.is_empty() {
            continue;
        }
        let dir = Path::new(rel).parent().map(|p| p.to_string_lossy().into_owned()).filter(|d| !d.is_empty()).unwrap_or_else(|| ".".into());
        tasks.extend(package_tasks(&pkg, &dir, true));
    }
    if tasks.is_empty() { None } else { Some(DetectedRunner { id: "pkg", label: "Pkg", command_prefix: resolve_package_runner(cwd).into(), tasks }) }
}

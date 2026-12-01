//! 시작 환경 층(원본 `packages/utils/src/env.ts:203-457`·`env-file.ts`).
//!
//! 원본은 모듈을 읽어 들이는 순간 프로세스 환경에 다음 층을 얹는다. 값이 비었거나 없는 키만 채우고, 먼저 채운 층이 이긴다.
//! 1. 프로젝트(cwd) `.env` 층. 원본 컴파일본은 `NODE_ENV`와 상관없이 development 층을 쓴다(`.env`·`.env.development`·
//!    `.env.local`·`.env.development.local`, 뒤 파일이 이김, 2026-11-23 실측 `parity/env_layer_probe.py`). `$VAR`·`${VAR}`·`${VAR:-기본}` 확장.
//! 2. 에이전트 `.env`, 3. 설정 루트 `.env`, 4. `~/.env`, 5. 홈 셸 rc(`.zshenv`·`.zprofile`·`.zshrc`·`.bash_profile`·`.bashrc`)의 단순 대입.
//!
//! 프로젝트 층은 금지 이름(`PROJECT_DENIED`)을 넣지 않고, 이어받은 값이 프로젝트 선언과 같으면 지운다(출처를 가릴 수 없다).
//! 실행기 전용 이름(`LAUNCHER_ONLY`)은 어느 층에서도 넣지 않는다.
//!
//! 자격증명은 이 병합 환경을 그대로 쓰지 않는다(원본 `$credentialEnv`). 프로젝트 층이 넣은 값은 건너뛰고 뒤 층의 값으로 간다:
//! [`credential_var`]를 쓴다.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 원본 `PROJECT_DENIED_ENV_NAMES`.
const PROJECT_DENIED: [&str; 6] = ["NODE_TLS_REJECT_UNAUTHORIZED", "GJC_HARNESS_SOCKET_DIR", "GJC_HARNESS_ROOT_REGISTRY_DIR", "HINDSIGHT_API_URL", "PI_COMPILED", "GJC_SDK_DISABLE"];

/// 원본 `LAUNCHER_ONLY_ENV_NAMES`.
const LAUNCHER_ONLY: [&str; 14] = [
    "GJC_MANAGED_OWNER_CHILD_TOKEN",
    "GJC_MANAGED_OWNER_RUN_ID",
    "GJC_MANAGED_OWNER_INCARNATION",
    "GJC_MANAGED_OWNER_LAUNCH_BASELINE",
    "GJC_MANAGED_OWNER_REDACT_COMMAND",
    "GJC_MANAGED_OWNER_PREDECESSOR_TOKEN",
    "GJC_MANAGED_OWNER_PREDECESSOR_GENERATION",
    "GJC_MANAGED_OWNER_PREDECESSOR_RUN_ID",
    "GJC_MANAGED_OWNER_PREDECESSOR_INCARNATION",
    "GJC_MANAGED_OWNER_TRANSCRIPT_PATH",
    "GJC_TMUX_OWNER_STATE_DIR",
    "GJC_TMUX_OWNER_GENERATION",
    "GJC_TMUX_OWNER_SERVER_KEY",
    "GJC_TMUX_LAUNCHED",
];

const PROJECT_FILES: [&str; 4] = [".env", ".env.development", ".env.local", ".env.development.local"];
const SHELL_FILES: [&str; 5] = [".zshenv", ".zprofile", ".zshrc", ".bash_profile", ".bashrc"];

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 원본 `readEnvFile`: 보통 파일만 읽는다(FIFO·장치는 막힐 수 있다). 없거나 못 읽으면 `None`.
fn read_env_file(path: &Path) -> Option<String> {
    std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    std::fs::read_to_string(path).ok()
}

/// `export` 접두와 이름·구분자(`=`, dotenv는 `:`도)를 떼어 (이름, 값 원문)을 준다.
fn split_assignment(line: &str, colon: bool) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("export").filter(|r| r.starts_with(char::is_whitespace)).map_or(line, str::trim_start);
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
    let (name, after) = rest.split_at(end);
    if !is_env_name(name) {
        return None;
    }
    let after = if colon { after.trim_start() } else { after };
    let value = after.strip_prefix('=').or_else(|| if colon { after.strip_prefix(':') } else { None })?;
    Some((name, if colon { value.trim_start() } else { value }))
}

/// 원본 `stripInlineDotenvComment`.
fn strip_dotenv_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        if quote.is_none() && c == b'\\' && matches!(next, Some(b'"' | b'\'')) {
            i += 2;
            continue;
        }
        if quote.is_some() && c == b'\\' {
            i += 2;
            continue;
        }
        if (c == b'"' || c == b'\'') && quote.is_none_or(|q| q == c) {
            quote = if quote.is_some() { None } else { Some(c) };
        } else if c == b'#' && quote.is_none() {
            return value[..i].trim_end();
        }
        i += 1;
    }
    value.trim_end()
}

/// 원본 `stripInlineShellComment`: `#` 앞에 공백이 있어야 주석이다.
fn strip_shell_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' {
            i += 2;
            continue;
        }
        if (c == b'"' || c == b'\'') && quote.is_none_or(|q| q == c) {
            quote = if quote.is_some() { None } else { Some(c) };
        } else if c == b'#' && quote.is_none() && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return value[..i].trim_end();
        }
        i += 1;
    }
    value.trim_end()
}

/// 원본 `dotenvQuotedLiteral`: 따옴표 값은 처음 닫는 따옴표에서 끝나고 뒤는 버린다.
fn dotenv_quoted_literal(value: &str) -> &str {
    let Some(opener @ (b'"' | b'\'')) = value.as_bytes().first().copied() else { return value };
    let bytes = value.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == opener {
            return &value[1..i];
        }
        i += 1;
    }
    if value.len() >= 2 && value.ends_with(opener as char) { &value[1..value.len() - 1] } else { value }
}

/// 원본 `parseEnvFileContent`(dotenv). 같은 키는 뒤 줄이 이긴다.
pub fn parse_dotenv(content: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((name, raw)) = split_assignment(trimmed, true) else { continue };
        let value = dotenv_quoted_literal(strip_dotenv_comment(raw).trim());
        if value.contains('\0') {
            continue;
        }
        out.retain(|(k, _)| k != name);
        out.push((name.to_string(), value.to_string()));
    }
    out
}

/// 원본 `parseShellEnvFile`: 셸 코드를 돌리지 않고 단순 대입만 읽는다. `$`·백틱이 든 값은 버린다.
pub fn parse_shell_env(content: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((name, raw)) = split_assignment(trimmed, false) else { continue };
        let mut value = strip_shell_comment(raw).trim();
        if let Some(v) = value.strip_suffix(';') {
            value = v.trim_end();
        }
        if value.len() >= 2 && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\''))) {
            value = &value[1..value.len() - 1];
        }
        if value.contains('\0') || value.contains(['$', '`']) {
            continue;
        }
        out.retain(|(k, _)| k != name);
        out.push((name.to_string(), value.to_string()));
    }
    out
}

/// 원본 `projectDeclarationIsDynamic`: `\$`가 아닌 `$`나 백틱이 있으면 불러올 때 확장되는 선언이다.
fn is_dynamic(value: &str) -> bool {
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

/// 원본 `decodeEscapedProjectLiteral`.
fn decode_escaped(value: &str) -> String {
    value.replace("\\$", "$")
}

fn find_closing_brace(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 1;
    let mut i = open + 2;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == '$' && chars.get(i + 1) == Some(&'{') {
            depth += 1;
            i += 1;
        } else if chars[i] == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// 원본 `expandProjectEnvValue`.
fn expand(value: &str, resolve: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && chars.get(i + 1) == Some(&'$') {
            out.push('$');
            i += 2;
            continue;
        }
        if c != '$' {
            out.push(c);
            i += 1;
            continue;
        }
        let mut name: Option<String> = None;
        let mut fallback: Option<String> = None;
        let mut end = i;
        if chars.get(i + 1) == Some(&'{') {
            if let Some(close) = find_closing_brace(&chars, i) {
                let expr: String = chars[i + 2..close].iter().collect();
                let (n, f) = match expr.split_once(":-") {
                    Some((n, f)) => (n, Some(f.to_string())),
                    None => (expr.as_str(), None),
                };
                if is_env_name(n) {
                    name = Some(n.to_string());
                    fallback = f;
                    end = close;
                }
            }
        } else {
            let n: String = chars[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
            if is_env_name(&n) {
                end = i + n.chars().count();
                name = Some(n);
            }
        }
        let Some(name) = name else {
            out.push('$');
            i += 1;
            continue;
        };
        match resolve(&name) {
            Some(v) => out.push_str(&v),
            None => {
                if let Some(f) = fallback {
                    out.push_str(&expand(&f, resolve));
                }
            }
        }
        i = end + 1;
    }
    out
}

/// 시작 환경 계산의 입력.
pub struct Sources<'a> {
    pub cwd: &'a Path,
    pub agent_env: PathBuf,
    pub config_root_env: PathBuf,
    pub home: Option<PathBuf>,
}

/// 계산 결과: 프로세스 환경에 넣을 것·지울 것, 그리고 프로젝트 층이 넣은 키(자격증명에서 건너뛸 값과 그 대신 쓸 뒤 층의 값).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub set: Vec<(String, String)>,
    pub remove: Vec<String>,
    pub project_injected: HashMap<String, (String, Option<String>)>,
}

fn file_layer(path: &Path, shell: bool) -> Vec<(String, String)> {
    read_env_file(path).map(|c| if shell { parse_shell_env(&c) } else { parse_dotenv(&c) }).unwrap_or_default()
}

/// 자격증명 값으로 쓸 수 있는가(원본 `resolveFileEnvValue`: 다듬어 비지 않은 값).
fn credential_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty() && !trimmed.contains('\0')).then(|| trimmed.to_string())
}

/// 이어받은 환경(`inherited`)과 파일 층으로 시작 환경을 계산한다. 파일을 읽을 뿐 환경은 바꾸지 않는다.
pub fn plan(inherited: &HashMap<String, String>, sources: &Sources<'_>) -> Plan {
    // 1. 프로젝트 층: 파일별로 읽어 뒤 파일이 이기게 합친다.
    let mut project: Vec<(String, String)> = Vec::new();
    for file in PROJECT_FILES {
        for (k, v) in file_layer(&sources.cwd.join(file), false) {
            project.retain(|(pk, _)| *pk != k);
            project.push((k, v));
        }
    }
    let declared: HashMap<&str, &str> = project.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut resolved: HashMap<String, String> = HashMap::new();
    let mut resolving: Vec<String> = Vec::new();
    fn resolve_project(key: &str, inherited: &HashMap<String, String>, declared: &HashMap<&str, &str>, resolved: &mut HashMap<String, String>, resolving: &mut Vec<String>) -> Option<String> {
        if let Some(v) = inherited.get(key) {
            return Some(v.clone());
        }
        if let Some(v) = resolved.get(key) {
            return Some(v.clone());
        }
        let raw = *declared.get(key)?;
        if resolving.iter().any(|k| k == key) {
            return None;
        }
        resolving.push(key.to_string());
        let value = expand(raw, &mut |name| resolve_project(name, inherited, declared, resolved, resolving));
        resolving.pop();
        resolved.insert(key.to_string(), value.clone());
        Some(value)
    }
    let mut project_loaded: Vec<(String, String)> = Vec::new();
    for (k, raw) in &project {
        let value = expand(raw, &mut |name| resolve_project(name, inherited, &declared, &mut resolved, &mut resolving));
        project_loaded.push((k.clone(), value));
    }

    let mut out = Plan::default();
    // 금지 이름: 이어받은 값이 프로젝트 선언과 같거나 선언이 동적이면 출처를 가릴 수 없으니 지운다.
    for name in PROJECT_DENIED {
        let Some(raw) = declared.get(name) else { continue };
        let dynamic = is_dynamic(raw);
        let literal = decode_escaped(raw);
        if let Some(runtime) = inherited.get(name)
            && (dynamic || *runtime == literal || runtime.trim() == literal)
        {
            out.remove.push(name.to_string());
        }
    }

    let home_layers: Vec<Vec<(String, String)>> = {
        let mut layers = vec![file_layer(&sources.agent_env, false), file_layer(&sources.config_root_env, false)];
        if let Some(home) = &sources.home {
            layers.push(file_layer(&home.join(".env"), false));
            let mut shell: Vec<(String, String)> = Vec::new();
            for file in SHELL_FILES {
                for (k, v) in file_layer(&home.join(file), true) {
                    shell.retain(|(sk, _)| *sk != k);
                    shell.push((k, v));
                }
            }
            layers.push(shell);
        }
        layers
    };

    // 현재 값(이어받은 값 위에 이번 계획을 얹은 것)이 비었을 때만 넣는다.
    let mut current: HashMap<String, String> = inherited.clone();
    for name in &out.remove {
        current.remove(name);
    }
    let mut install = |k: &str, v: &str, out: &mut Plan| -> bool {
        if LAUNCHER_ONLY.contains(&k) || current.get(k).is_some_and(|c| !c.is_empty()) {
            return false;
        }
        current.insert(k.to_string(), v.to_string());
        out.set.retain(|(sk, _)| sk != k);
        out.set.push((k.to_string(), v.to_string()));
        true
    };
    for (k, v) in &project_loaded {
        if PROJECT_DENIED.contains(&k.as_str()) || v.contains('\0') {
            continue;
        }
        if install(k, v, &mut out) {
            // 자격증명은 이 값을 건너뛰고 뒤 층(에이전트·설정 루트·홈·rc)의 첫 값을 쓴다.
            let fallback = home_layers.iter().find_map(|layer| layer.iter().find(|(lk, _)| lk == k).and_then(|(_, lv)| credential_value(lv)));
            out.project_injected.insert(k.clone(), (v.clone(), fallback));
        }
    }
    for layer in &home_layers {
        for (k, v) in layer {
            install(k, v, &mut out);
        }
    }
    out
}

static PROJECT_INJECTED: OnceLock<HashMap<String, (String, Option<String>)>> = OnceLock::new();

/// 시작할 때 한 번, 다른 스레드가 생기기 전에 부른다: 계획을 프로세스 환경에 반영하고 프로젝트 층의 출처를 기억한다.
///
/// # Safety
/// 프로세스 환경을 바꾸므로 다른 스레드가 환경을 읽거나 쓰는 중이면 안 된다(`std::env::set_var`의 조건).
pub unsafe fn apply(sources: &Sources<'_>) {
    let inherited: HashMap<String, String> = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    let plan = plan(&inherited, sources);
    for name in &plan.remove {
        // SAFETY: 호출자가 단일 스레드임을 보장한다.
        unsafe { std::env::remove_var(name) };
    }
    for (k, v) in &plan.set {
        // SAFETY: 위와 같다.
        unsafe { std::env::set_var(k, v) };
    }
    let _ = PROJECT_INJECTED.set(plan.project_injected);
}

/// 자격증명용 환경 조회(원본 `$credentialEnv`): 프로젝트 `.env` 층이 넣은 값은 쓰지 않고 뒤 층의 값으로 간다.
/// 값은 다듬어 비지 않을 때만 준다.
pub fn credential_var(name: &str) -> Option<String> {
    let live = std::env::var(name).ok();
    if let Some((injected, fallback)) = PROJECT_INJECTED.get().and_then(|m| m.get(name))
        && live.as_deref() == Some(injected.as_str())
    {
        return fallback.clone();
    }
    live.as_deref().and_then(credential_value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn dotenv_parse_follows_bun_rules() {
        let parsed: HashMap<String, String> = parse_dotenv("A=1\nexport B = two\nC: three\nD=v # note\nE=\"q v\" tail\nF='x#y'\n# c\nG=a\\#b\n1BAD=x\nA=last\n").into_iter().collect();
        assert_eq!(parsed["A"], "last");
        assert_eq!(parsed["B"], "two");
        assert_eq!(parsed["C"], "three");
        assert_eq!(parsed["D"], "v");
        assert_eq!(parsed["E"], "q v");
        assert_eq!(parsed["F"], "x#y");
        assert_eq!(parsed["G"], "a\\");
        assert!(!parsed.contains_key("1BAD"));
    }

    #[test]
    fn shell_parse_skips_dynamic_values_and_needs_space_before_comment() {
        let parsed: HashMap<String, String> = parse_shell_env("export A=1\nB=$HOME/x\nC='semi';\nD=c1 # tail\nE=a#b\nF=`date`\nexport G=\"g v\"\nexportH=1\n").into_iter().collect();
        assert_eq!(parsed["A"], "1");
        assert!(!parsed.contains_key("B"));
        assert_eq!(parsed["C"], "semi");
        assert_eq!(parsed["D"], "c1");
        assert_eq!(parsed["E"], "a#b");
        assert!(!parsed.contains_key("F"));
        assert_eq!(parsed["G"], "g v");
        assert_eq!(parsed["exportH"], "1");
    }

    #[test]
    fn expansion_handles_braces_defaults_escapes_and_cycles() {
        let mut env = |n: &str| (n == "X").then(|| "x".to_string());
        assert_eq!(expand("${X}-$X-${NOPE:-d${X}}-a\\$b-$-${1}", &mut env), "x-x-dx-a$b-$-${1}");
    }

    #[test]
    fn layers_fill_only_empty_keys_in_order_and_guard_project_values() {
        let dir = std::env::temp_dir().join(format!("gjcn-startup-env-{}", std::process::id()));
        let (work, home) = (dir.join("w"), dir.join("h"));
        write(&work.join(".env"), "P=p\nORDER1=project\nEXP=${P}-x\nGJC_SDK_DISABLE=1\nGJC_TMUX_LAUNCHED=1\nEMPTY=from-project\nSET=from-project\nAPI_KEY=project-key\nLOOP=${LOOP}z\n");
        write(&work.join(".env.development"), "ORDER2=project-dev\n");
        write(&work.join(".env.test"), "T=never\n");
        write(&home.join(".gjc/agent/.env"), "ORDER1=agent\nORDER2=agent\nORDER3=agent\nAPI_KEY= agent-key \n");
        write(&home.join(".gjc/.env"), "ORDER3=root\nORDER4=root\n");
        write(&home.join(".env"), "ORDER4=home\nH=h\n");
        write(&home.join(".bashrc"), "export RC=rc\nORDER5=bashrc\n");
        write(&home.join(".zshrc"), "ORDER5=zshrc\n");
        let inherited: HashMap<String, String> = [("EMPTY", ""), ("SET", "inherited"), ("GJC_SDK_DISABLE", "1")].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let sources = Sources { cwd: &work, agent_env: home.join(".gjc/agent/.env"), config_root_env: home.join(".gjc/.env"), home: Some(home.clone()) };
        let plan = plan(&inherited, &sources);
        let set: HashMap<&str, &str> = plan.set.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(set["P"], "p");
        assert_eq!(set["EXP"], "p-x");
        // 원본 `resolveProjectValue`와 같이 자기 참조는 안쪽에서 빈 값이 되고 바깥에서 한 번 더 붙는다.
        assert_eq!(set["LOOP"], "zz");
        assert_eq!(set["ORDER1"], "project");
        assert_eq!(set["ORDER2"], "project-dev");
        assert_eq!(set["ORDER3"], "agent");
        assert_eq!(set["ORDER4"], "root");
        assert_eq!(set["ORDER5"], "bashrc");
        assert_eq!(set["H"], "h");
        assert_eq!(set["RC"], "rc");
        assert_eq!(set["EMPTY"], "from-project");
        assert!(!set.contains_key("SET"));
        assert!(!set.contains_key("T"));
        assert!(!set.contains_key("GJC_TMUX_LAUNCHED"));
        assert!(!set.contains_key("GJC_SDK_DISABLE"));
        assert_eq!(plan.remove, vec!["GJC_SDK_DISABLE".to_string()]);
        assert_eq!(plan.project_injected["API_KEY"], ("project-key".to_string(), Some("agent-key".to_string())));
        assert_eq!(plan.project_injected["P"], ("p".to_string(), None));
        assert!(!plan.project_injected.contains_key("ORDER3"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

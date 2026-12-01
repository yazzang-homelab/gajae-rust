//! 프로세스 환경 + cwd `.env` 겹침. 원본은 Bun 컴파일 바이너리라 cwd의 `.env`·`.env.<NODE_ENV>`·`.env.local`을 시작할 때
//! `process.env`에 자동으로 읽어 넣는다(0단계 실측, `parity/out/coordinator/s0-orig*.json`의 `dotenv:*`).
//!
//! 실측한 규칙:
//! - 읽는 파일은 cwd의 `.env` < `.env.development`(NODE_ENV가 없을 때) < `.env.local`이다. 상위 디렉터리는 보지 않는다.
//! - 프로세스 환경이 우선한다. 단, 프로세스 값이 빈 문자열이면 `.env` 값이 덮는다.
//! - 줄: `export ` 접두 허용, `KEY = value`의 공백은 잘린다, `=`가 없는 줄은 버린다, 같은 키는 뒤가 이긴다, `\r`은 무시된다.
//! - 값: 따옴표(`"`·`'`) 값은 닫는 따옴표까지가 값이고 뒤는 버린다(이스케이프 해석 없음), 닫는 따옴표가 없으면 줄 전체(따옴표 포함)가 값이다.
//!   따옴표 없는 값은 첫 `#`부터 버린다. 백틱은 따옴표가 아니다.
//! - `$NAME`·`${NAME}`은 따옴표 종류와 상관없이 펼친다(프로세스 값, 없으면 앞서 읽은 키, 그래도 없으면 빈 문자열). `\$`는 그대로 둔다.

use std::collections::HashMap;
use std::path::Path;

/// 프로세스 환경과 `.env` 겹침을 합친 환경.
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: HashMap<String, String>,
    /// `.env` 파일들이 선언한 값(`GJC_WORKTREE_DIR`처럼 프로젝트 선언을 가려내는 데 쓴다).
    declared: HashMap<String, String>,
}

impl Env {
    /// 현재 프로세스 환경에 cwd `.env`를 겹친다.
    pub fn load(cwd: &Path) -> Env {
        let process: HashMap<String, String> = std::env::vars().collect();
        Env::with_dotenv(process, cwd)
    }

    /// 주어진 프로세스 환경에 cwd `.env`를 겹친다(시험용 진입점).
    pub fn with_dotenv(process: HashMap<String, String>, cwd: &Path) -> Env {
        let node_env = process.get("NODE_ENV").map(String::as_str);
        let mut names = vec![".env".to_string()];
        match node_env {
            Some("production") => names.push(".env.production".into()),
            Some("test") => names.push(".env.test".into()),
            _ => names.push(".env.development".into()),
        }
        if node_env != Some("test") {
            names.push(".env.local".into());
        }
        let mut declared: HashMap<String, String> = HashMap::new();
        for name in names {
            let Ok(bytes) = std::fs::read(cwd.join(&name)) else { continue };
            parse_into(&String::from_utf8_lossy(&bytes), &process, &mut declared);
        }
        let mut vars = process;
        for (key, value) in &declared {
            if vars.get(key).is_none_or(String::is_empty) {
                vars.insert(key.clone(), value.clone());
            }
        }
        Env { vars, declared }
    }

    /// 시험·호출부가 만든 환경 그대로(`.env` 없음).
    pub fn from_map(vars: HashMap<String, String>) -> Env {
        Env { vars, declared: HashMap::new() }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str)
    }

    /// `.env` 파일이 선언한 값.
    pub fn declared(&self, key: &str) -> Option<&str> {
        self.declared.get(key).map(String::as_str)
    }
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn expand(value: &str, process: &HashMap<String, String>, earlier: &HashMap<String, String>) -> String {
    let chars: Vec<char> = value.chars().collect();
    let lookup = |name: &str| -> String {
        process.get(name).filter(|v| !v.is_empty()).or_else(|| earlier.get(name)).cloned().unwrap_or_default()
    };
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && chars.get(i + 1) == Some(&'$') {
            out.push('\\');
            out.push('$');
            i += 2;
        } else if c == '$' && chars.get(i + 1) == Some(&'{') {
            if let Some(end) = chars[i + 2..].iter().position(|&x| x == '}') {
                let name: String = chars[i + 2..i + 2 + end].iter().collect();
                out.push_str(&lookup(&name));
                i += end + 3;
            } else {
                out.push(c);
                i += 1;
            }
        } else if c == '$' && chars.get(i + 1).is_some_and(|&n| is_name_start(n)) {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let name: String = chars[i + 1..j].iter().collect();
            out.push_str(&lookup(&name));
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn parse_into(text: &str, process: &HashMap<String, String>, declared: &mut HashMap<String, String>) {
    for raw_line in text.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((key, rest)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let rest = rest.trim_start();
        let value = match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => match rest[1..].find(quote) {
                Some(end) => rest[1..1 + end].to_string(),
                None => rest.trim_end().to_string(),
            },
            _ => rest.split('#').next().unwrap_or("").trim().to_string(),
        };
        let value = expand(&value, process, declared);
        declared.insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in files {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        dir
    }

    #[test]
    fn local_beats_development_beats_base_and_process_wins() {
        let dir = dir_with(&[(".env", "A=base\nB=base\nC=base\n"), (".env.development", "A=dev\nB=dev\n"), (".env.local", "A=local\n"), (".env.production", "A=prod\n")]);
        let env = Env::with_dotenv(map(&[("C", "proc")]), dir.path());
        assert_eq!((env.get("A"), env.get("B"), env.get("C")), (Some("local"), Some("dev"), Some("proc")));
    }

    #[test]
    fn empty_process_value_is_overridden() {
        let dir = dir_with(&[(".env", "A=file\n")]);
        assert_eq!(Env::with_dotenv(map(&[("A", "")]), dir.path()).get("A"), Some("file"));
    }

    #[test]
    fn node_env_selects_file_and_test_skips_local() {
        let dir = dir_with(&[(".env.production", "A=prod\n"), (".env.test", "A=test\n"), (".env.local", "B=local\n")]);
        assert_eq!(Env::with_dotenv(map(&[("NODE_ENV", "production")]), dir.path()).get("A"), Some("prod"));
        let env = Env::with_dotenv(map(&[("NODE_ENV", "test")]), dir.path());
        assert_eq!((env.get("A"), env.get("B")), (Some("test"), None));
    }

    #[test]
    fn line_syntax_matches_measurement() {
        let text = "# c\r\nexport A=\"quoted val\" # tail\r\nB='single q'\nC = spaced \nNOEQUALS\nD=a#b c\nE=\"unterminated\nF=`bt`\nG=\"q # r\" z\nH=first\nH=second\nI=\"multi\\nline\"\nJ=\n";
        let mut declared = HashMap::new();
        parse_into(text, &HashMap::new(), &mut declared);
        let get = |k: &str| declared.get(k).map(String::as_str);
        assert_eq!(get("A"), Some("quoted val"));
        assert_eq!(get("B"), Some("single q"));
        assert_eq!(get("C"), Some("spaced"));
        assert_eq!(get("NOEQUALS"), None);
        assert_eq!(get("D"), Some("a"));
        assert_eq!(get("E"), Some("\"unterminated"));
        assert_eq!(get("F"), Some("`bt`"));
        assert_eq!(get("G"), Some("q # r"));
        assert_eq!(get("H"), Some("second"));
        assert_eq!(get("I"), Some("multi\\nline"));
        assert_eq!(get("J"), Some(""));
    }

    #[test]
    fn expansion_uses_process_then_earlier_keys() {
        let mut declared = HashMap::new();
        parse_into("R=pre-$HOME-x\nP=${UNDEFINED_ZZ}end\nS=${R}_y\nQ='${HOME} a # b'\nE=back\\slash \\$HOME\n", &map(&[("HOME", "/h")]), &mut declared);
        assert_eq!(declared["R"], "pre-/h-x");
        assert_eq!(declared["P"], "end");
        assert_eq!(declared["S"], "pre-/h-x_y");
        assert_eq!(declared["Q"], "/h a # b");
        assert_eq!(declared["E"], "back\\slash \\$HOME");
    }

    #[test]
    fn parent_directories_are_not_searched() {
        let dir = dir_with(&[(".env", "A=parent\n")]);
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        assert_eq!(Env::with_dotenv(HashMap::new(), &child).get("A"), None);
    }
}

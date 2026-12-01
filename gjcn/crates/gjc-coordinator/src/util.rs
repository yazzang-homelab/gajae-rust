//! JS 의미를 그대로 따르는 작은 도우미: `String.prototype.trim`, `path.resolve`·`path.relative`·`path.join`, `String(value)`, 정수 파싱.

use std::path::{Path, PathBuf};

use gjc_sdk_state::js::js_number;
use serde_json::Value;

/// JS `trim`이 자르는 공백(`WhiteSpace`와 `LineTerminator`). Rust `char::is_whitespace`와 U+0085·U+FEFF에서 다르다.
pub fn is_js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// 원본 `COORDINATOR_SESSION_ID_PATTERN`: `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`(question-state.ts 403).
pub fn valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=128).contains(&bytes.len()) && bytes[0].is_ascii_alphanumeric() && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// JS `String.prototype.trim`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// JS `String(value)`: 템플릿 문자열 `${value}`가 값을 글자로 바꾸는 방식(`undefined`는 호출부가 처리한다).
pub fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(|v| if v.is_null() { String::new() } else { js_to_string(v) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// JS `path.resolve(p)`(posix): 상대 경로는 cwd 기준, `.`·`..`·중복 `/`를 정리하고 끝의 `/`를 뗀다.
pub fn path_resolve(p: &str, cwd: &Path) -> PathBuf {
    let joined = if p.starts_with('/') { p.to_string() } else { format!("{}/{p}", cwd.display()) };
    normalize_absolute(&joined)
}

fn normalize_absolute(path: &str) -> PathBuf {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    PathBuf::from(format!("/{}", parts.join("/")))
}

/// JS `path.join(base, ...rest)`(posix, 결과는 정규화). base가 비어 있지 않다고 가정한다.
pub fn path_join(base: &Path, rest: &[&str]) -> PathBuf {
    let mut text = base.display().to_string();
    for part in rest {
        text.push('/');
        text.push_str(part);
    }
    if text.starts_with('/') {
        normalize_absolute(&text)
    } else {
        // 상대 경로는 `.`·`..`만 정리한다(원본 `path.join`).
        let mut parts: Vec<&str> = Vec::new();
        for part in text.split('/') {
            match part {
                "" | "." => {}
                ".." if parts.last().is_some_and(|last| *last != "..") => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        PathBuf::from(if parts.is_empty() { ".".to_string() } else { parts.join("/") })
    }
}

/// JS `path.relative(from, to)`(둘 다 정규화된 절대 경로).
fn path_relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let common = from.iter().zip(to.iter()).take_while(|(a, b)| a == b).count();
    let mut out: Vec<&str> = vec![".."; from.len() - common];
    out.extend(&to[common..]);
    out.join("/")
}

/// 원본 `isInside(candidate, root)`(policy.ts 150-153): `relative.startsWith("..")`를 글자 그대로 본다(`..foo` 같은 이름도 밖으로 친다).
pub fn is_inside(candidate: &Path, root: &Path) -> bool {
    let relative = path_relative(&root.display().to_string(), &candidate.display().to_string());
    relative.is_empty() || (!relative.starts_with("..") && !relative.starts_with('/'))
}

/// 원본 `parsePositiveInt`: 십진 숫자만 받고, 안전한 양의 정수일 때만 값을 낸다.
pub fn parse_positive_int(value: Option<&str>) -> Option<u64> {
    let trimmed = js_trim(value.unwrap_or(""));
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed: u64 = trimmed.parse().ok()?;
    (parsed > 0 && parsed <= 9_007_199_254_740_991).then_some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_follows_js_whitespace() {
        assert_eq!(js_trim("\u{feff} a\u{a0}\n"), "a");
        assert_eq!(js_trim("\u{85}a"), "\u{85}a");
    }

    #[test]
    fn js_string_coercions() {
        use serde_json::json;
        assert_eq!(js_to_string(&json!(5)), "5");
        assert_eq!(js_to_string(&json!(1.5)), "1.5");
        assert_eq!(js_to_string(&json!(1e21)), "1e+21");
        assert_eq!(js_to_string(&json!([1, null, "a", [2, 3]])), "1,,a,2,3");
        assert_eq!(js_to_string(&json!({"a": 1})), "[object Object]");
        assert_eq!(js_to_string(&json!(null)), "null");
    }

    #[test]
    fn resolve_and_inside() {
        let cwd = Path::new("/w/x");
        assert_eq!(path_resolve("../y//z/./", cwd), PathBuf::from("/w/y/z"));
        assert_eq!(path_resolve("/a/../..", cwd), PathBuf::from("/"));
        assert!(is_inside(Path::new("/w/x"), Path::new("/w/x")));
        assert!(is_inside(Path::new("/w/x/a/b"), Path::new("/w/x")));
        assert!(!is_inside(Path::new("/w/y"), Path::new("/w/x")));
        // 루트가 `/`이면 모든 절대 경로가 안이다.
        assert!(is_inside(Path::new("/a"), Path::new("/")));
        // `..`로 시작하는 이름은 글자 그대로 밖으로 본다(원본 quirk).
        assert!(!is_inside(Path::new("/w/x/..foo"), Path::new("/w/x")));
    }

    #[test]
    fn positive_int_only_plain_digits() {
        assert_eq!(parse_positive_int(Some(" 64 ")), Some(64));
        assert_eq!(parse_positive_int(Some("64KB")), None);
        assert_eq!(parse_positive_int(Some("0")), None);
        assert_eq!(parse_positive_int(Some("9007199254740992")), None);
        assert_eq!(parse_positive_int(None), None);
    }
}

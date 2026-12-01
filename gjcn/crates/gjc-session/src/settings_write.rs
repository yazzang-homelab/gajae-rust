//! 전역 설정 `config.yml` 쓰기(원본 `Settings.set`이 `Bun.YAML.stringify(…, null, 2)`로 다시 쓰는 모양).
//!
//! 읽은 YAML을 키 순서 그대로 들고 한 경로의 값을 바꿔 다시 쓴다. 원본 출력의 실측 모양: 하위 맵·배열을 가진 키는 `key: `(콜론 뒤 공백)
//! 다음 줄에 두 칸 들여쓰기, 빈 맵·배열은 `{}`·`[]`를 다음 줄에, 문자열은 YAML 해석이 달라질 수 있으면 큰따옴표로 감싼다.
//!
//! 이식하지 않은 것(이유): 원본이 쓸 때 함께 덧붙이는 `configSchemaVersion`·`lastChangelogVersion`(시작 시 마이그레이션이 하는 일이라
//! 이 쓰기 경로와 무관하다), YAML 주석 보존(원본도 다시 쓰며 잃는다), 여러 줄 문자열의 블록 표기(원본 실측 없음).

use std::path::Path;

use serde_json::{Map, Value};

use crate::paths::Paths;

fn needs_quote(s: &str) -> bool {
    if s.is_empty() || s.starts_with(' ') || s.ends_with(' ') {
        return true;
    }
    if s.starts_with(['#', '@', '`', '*', '&', '!', '%', '|', '>', '{', '[', '-', '?']) {
        return true;
    }
    if s.contains(['#', '\'', '"', '\n', '\r', '\t', ',']) || s.contains(": ") || s.ends_with(':') {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(lower.as_str(), "y" | "n" | "yes" | "no" | "on" | "off" | "true" | "false" | "null" | "~") {
        return true;
    }
    let numeric = s.trim_start_matches(['+', '-']);
    numeric.starts_with(|c: char| c.is_ascii_digit()) && numeric.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
        || s.starts_with('.') && s[1..].starts_with(|c: char| c.is_ascii_digit())
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn scalar(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => if needs_quote(s) { quote(s) } else { s.clone() },
        _ => unreachable!("스칼라가 아님"),
    }
}

fn key_text(k: &str) -> String {
    if needs_quote(k) { quote(k) } else { k.to_string() }
}

fn emit(v: &Value, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                match child {
                    Value::Object(m) if !m.is_empty() => {
                        out.push_str(&format!("{pad}{}: \n", key_text(k)));
                        emit(child, indent + 2, out);
                    }
                    Value::Array(a) if !a.is_empty() => {
                        out.push_str(&format!("{pad}{}: \n", key_text(k)));
                        emit(child, indent + 2, out);
                    }
                    Value::Object(_) => out.push_str(&format!("{pad}{}: \n{pad}  {{}}\n", key_text(k))),
                    Value::Array(_) => out.push_str(&format!("{pad}{}: \n{pad}  []\n", key_text(k))),
                    other => out.push_str(&format!("{pad}{}: {}\n", key_text(k), scalar(other))),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(m) if !m.is_empty() => {
                        let mut inner = String::new();
                        emit(item, indent + 2, &mut inner);
                        // 첫 줄의 들여쓰기를 `- `로 바꾼다.
                        out.push_str(&format!("{pad}- {}", &inner[indent + 2..]));
                    }
                    Value::Object(_) => out.push_str(&format!("{pad}- {{}}\n")),
                    Value::Array(_) => out.push_str(&format!("{pad}- []\n")),
                    other => out.push_str(&format!("{pad}- {}\n", scalar(other))),
                }
            }
        }
        other => out.push_str(&format!("{pad}{}\n", scalar(other))),
    }
}

/// 맵을 원본 모양의 YAML로 쓴다(끝 줄바꿈 없음: 원본 `Bun.YAML.stringify`의 출력 그대로).
/// serde_yaml은 숫자로 시작하는 긴 16진 문자열(SHA-256 지문)을 `"…"`로 인용하지만 원본은 그냥 쓰므로,
/// 소문자 16진 64글자(숫자만은 아닌 것)의 인용을 푼다(숫자만인 지문은 양쪽 다 인용해 둔다).
pub fn stringify(v: &Value) -> String {
    let mut out = String::new();
    emit(v, 0, &mut out);
    let mut text = out.trim_end_matches('\n').to_string();
    if text.contains(": \"") {
        text = text
            .lines()
            .map(|line| match line.rsplit_once(": \"") {
                Some((head, tail)) => {
                    let inner = tail.strip_suffix('"');
                    match inner {
                        Some(s) if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s.bytes().any(|b| b.is_ascii_lowercase()) => format!("{head}: {s}"),
                        _ => line.to_string(),
                    }
                }
                None => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    text
}

/// 점으로 이은 경로(`theme.dark`)의 값을 바꾼다. 중간에 맵이 아닌 값이 있으면 맵으로 바꾼다.
fn set_path(root: &mut Value, path: &str, value: Value) {
    let mut cur = root;
    let parts: Vec<&str> = path.split('.').collect();
    for (i, part) in parts.iter().enumerate() {
        if !cur.is_object() {
            *cur = Value::Object(Map::new());
        }
        let map = cur.as_object_mut().expect("맵");
        if i + 1 == parts.len() {
            map.insert((*part).to_string(), value);
            return;
        }
        cur = map.entry((*part).to_string()).or_insert_with(|| Value::Object(Map::new()));
    }
}

/// 전역 `config.yml`에 값 하나를 쓴다. 파일이 없으면 새로 만든다. 기존 파일이 YAML로 읽히지 않으면 쓰지 않고 오류를 낸다
/// (원본 `canWriteDurableConfig` 거절과 같은 문구).
pub fn set_global(paths: &Paths, path: &str, value: Value) -> Result<(), String> {
    let file = paths.config_yml();
    let mut root = match std::fs::read_to_string(&file) {
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => Value::Object(o),
            Ok(Value::Null) => Value::Object(Map::new()),
            _ => return Err("Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.".into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => return Err(format!("Failed to read {}: {e}", file.display())),
    };
    set_path(&mut root, path, value);
    write_atomic(&file, &stringify(&root))
}
/// 점으로 이은 경로(`task.autorouting.tiers`)를 지운다. 중간에 맵이 아니거나 잎이 없으면 아무것도 하지 않는다
/// (원본 `deleteByPath`: 비어 버린 부모 객체는 그대로 둔다).
fn unset_path(root: &mut Value, path: &str) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for part in &parts[..parts.len() - 1] {
        let Some(next) = cur.as_object_mut().and_then(|m| m.get_mut(*part)).filter(|v| v.is_object()) else { return };
        cur = next;
    }
    if let Some(m) = cur.as_object_mut() {
        m.remove(parts[parts.len() - 1]);
    }
}

/// 한 배치 패치(원본 `SettingsAtomicPatch`의 set/unset).
pub enum BatchPatch {
    /// 경로를 값으로 둔다.
    Set(&'static str, Value),
    /// 경로를 지운다(없는 키도 성공).
    Unset(&'static str),
}

/// 전역 `config.yml`에 한 번의 읽기·쓰기로 패치 묶음을 적용한다(원본 `commitAtomicBatchWithCurrent`의 쓰기 면).
/// 읽기·파싱 규칙은 [`set_global`]과 같다.
pub fn batch_global(paths: &Paths, patches: &[BatchPatch]) -> Result<(), String> {
    let file = paths.config_yml();
    let mut root = match std::fs::read_to_string(&file) {
        Ok(text) => match serde_yaml_ng::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => Value::Object(o),
            Ok(Value::Null) => Value::Object(Map::new()),
            _ => return Err("Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.".into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(e) => return Err(format!("Failed to read {}: {e}", file.display())),
    };
    for patch in patches {
        match patch {
            BatchPatch::Set(path, value) => set_path(&mut root, path, value.clone()),
            BatchPatch::Unset(path) => unset_path(&mut root, path),
        }
    }
    write_atomic(&file, &stringify(&root))
}

fn write_atomic(file: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("Failed to write {}: {e}", file.display()))?;
    }
    let tmp = file.with_extension(format!("yml.tmp-{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("Failed to write {}: {e}", file.display()))?;
    std::fs::rename(&tmp, file).map_err(|e| format!("Failed to write {}: {e}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().expect("임시 폴더");
        let agent = dir.path().join("cfg").join("agent");
        std::fs::create_dir_all(&agent).expect("폴더");
        (dir, Paths::with_agent_dir(&agent))
    }

    #[test]
    fn 배치는_삽입_차례를_지키고_잎만_지운다() {
        let (_d, p) = paths();
        batch_global(
            &p,
            &[
                BatchPatch::Set("task.autorouting.tiers", serde_json::json!({"fast": ["mock/m"]})),
                BatchPatch::Set("task.autorouting.setup", serde_json::json!({"schema": 1, "providers": ["mock"]})),
                BatchPatch::Set("task.autorouting.provenance", serde_json::json!({"schema": 1})),
            ],
        )
        .expect("배치");
        let text = std::fs::read_to_string(p.config_yml()).expect("읽기");
        // 삽입 차례: tiers → setup → provenance.
        assert!(text.find("tiers:").unwrap() < text.find("setup:").unwrap() && text.find("setup:").unwrap() < text.find("provenance:").unwrap(), "{text}");
        // 지우기: 세 잎을 지우면 autorouting은 빈 맵으로 남고 부모는 푸지 않는다.
        batch_global(
            &p,
            &[
                BatchPatch::Unset("task.autorouting.tiers"),
                BatchPatch::Unset("task.autorouting.setup"),
                BatchPatch::Unset("task.autorouting.provenance"),
            ],
        )
        .expect("지우기");
        let root: Value = serde_yaml_ng::from_str(&std::fs::read_to_string(p.config_yml()).expect("읽기")).expect("파싱");
        assert_eq!(root["task"]["autorouting"], serde_json::json!({}));
    }
}

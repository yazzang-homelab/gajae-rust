//! SKILL.md 앞머리(YAML frontmatter) 해석. 원본 `packages/utils/src/frontmatter.ts`의 `parseFrontmatter`.
//!
//! 원본과 같게: BOM·CRLF 정규화와 HTML 주석 제거 뒤 `---` 블록을 찾고, 탭을 공백 둘로 바꿔 YAML을 읽는다.
//! 엄격한 읽기가 실패하면 "스칼라 줄 끝 쉼표"를 지운 판으로 한 번 더 시도하고, 그래도 실패하면 `key: value` 줄만 줍는다.
//! 키는 kebab-case를 camelCase로 바꾼다.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// 해석 결과: 앞머리 객체와 앞머리를 뺀(앞뒤 공백 제거한) 본문.
pub struct Parsed {
    pub frontmatter: Map<String, Value>,
    pub body: String,
}

/// 원본 `stripHtmlComments`: 닫히지 않은 `<!--`는 그대로 둔다.
fn strip_html_comments(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut from = 0usize;
    let mut i = 0usize;
    let mut stripped = false;
    while i < content.len() {
        let Some(rel) = content[i..].find("<!--") else { break };
        let start = i + rel;
        let Some(end_rel) = content[start + 4..].find("-->") else { break };
        let end = start + 4 + end_rel;
        out.push_str(&content[from..start]);
        from = end + 3;
        i = from;
        stripped = true;
    }
    if !stripped {
        return content.to_string();
    }
    out.push_str(&content[from..]);
    out
}

static LOOSE_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*[\w-]+\s*:\s+)(.+),(\s*)$").expect("정규식"));
static CLOSER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n---[ \t]*(?:\n|$)").expect("정규식"));
static SIMPLE_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([\w-]+):\s*(.*)$").expect("정규식"));

/// 원본 `stripLooseScalarTrailingCommas`.
fn strip_loose_trailing_commas(metadata: &str) -> String {
    metadata
        .split('\n')
        .map(|line| {
            let Some(c) = LOOSE_LINE.captures(line) else { return line.to_string() };
            let second = c.get(2).map_or("", |m| m.as_str());
            if second.trim_start().starts_with(['[', '{', '|', '>']) {
                return line.to_string();
            }
            format!("{}{}{}", &c[1], second, &c[3])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn as_record(value: Value) -> Result<Option<Map<String, Value>>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Object(m) => Ok(Some(m)),
        _ => Err("YAML frontmatter root must be an object".to_string()),
    }
}

fn parse_yaml_metadata(metadata: &str) -> Result<Option<Map<String, Value>>, String> {
    let normalized = metadata.replace('\t', "  ");
    let strict = serde_yaml_ng::from_str::<Value>(&normalized).map_err(|e| e.to_string()).and_then(as_record);
    match strict {
        Ok(v) => Ok(v),
        Err(strict_err) => {
            let loose = strip_loose_trailing_commas(&normalized);
            if loose == normalized {
                return Err(strict_err);
            }
            serde_yaml_ng::from_str::<Value>(&loose).map_err(|e| e.to_string()).and_then(as_record).map_err(|_| strict_err)
        }
    }
}

/// kebab-case → camelCase(`-` 뒤 소문자만).
fn kebab_to_camel(key: &str) -> String {
    if !key.contains('-') {
        return key.to_string();
    }
    let mut out = String::with_capacity(key.len());
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-' && chars.peek().is_some_and(char::is_ascii_lowercase) {
            if let Some(n) = chars.next() {
                out.push(n.to_ascii_uppercase());
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn normalize_keys(value: Value) -> Value {
    match value {
        Value::Array(a) => Value::Array(a.into_iter().map(normalize_keys).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (kebab_to_camel(&k), normalize_keys(v))).collect()),
        other => other,
    }
}

/// JS `String.prototype.trim`과 같은 공백 기준.
pub fn js_trim(s: &str) -> &str {
    crate::hashline::js_trim(s)
}

/// 원본 `parseFrontmatter(content)`(기본 옵션).
pub fn parse_frontmatter(content: &str) -> Parsed {
    let normalized = strip_html_comments(&content.strip_prefix('\u{feff}').unwrap_or(content).replace("\r\n", "\n").replace('\r', "\n"));
    // 여는 줄: 정확히 `---`(뒤 공백·탭 허용).
    let open_len = {
        let Some(rest) = normalized.strip_prefix("---") else { return Parsed { frontmatter: Map::new(), body: normalized } };
        let ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let after_ws = &rest[ws..];
        if after_ws.is_empty() {
            3 + ws
        } else if after_ws.starts_with('\n') {
            3 + ws + 1
        } else {
            return Parsed { frontmatter: Map::new(), body: normalized };
        }
    };
    let after_open = &normalized[3..];
    let Some(close) = CLOSER.find(after_open) else { return Parsed { frontmatter: Map::new(), body: normalized.clone() } };
    // JS `slice(a, b)`는 a > b면 빈 문자열이다(빈 블록 `---\n---`).
    let metadata = after_open.get(open_len - 3..close.start()).unwrap_or("");
    let body = js_trim(&after_open[close.end()..]).to_string();
    match parse_yaml_metadata(metadata) {
        Ok(loaded) => Parsed { frontmatter: normalize_keys(Value::Object(loaded.unwrap_or_default())).as_object().cloned().unwrap_or_default(), body },
        Err(_) => {
            // 단순 `key: value` 줄만 줍는다.
            let mut fm = Map::new();
            for line in metadata.split('\n') {
                if let Some(c) = SIMPLE_LINE.captures(line) {
                    fm.insert(c[1].to_string(), Value::String(js_trim(&c[2]).to_string()));
                }
            }
            Parsed { frontmatter: normalize_keys(Value::Object(fm)).as_object().cloned().unwrap_or_default(), body }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 앞머리와_본문을_나누고_키를_camel로_바꾼다() {
        let p = parse_frontmatter("---\nname: a\nuse-when: [x, y]\n---\n\n본문\n");
        assert_eq!(p.frontmatter["name"], "a");
        assert_eq!(p.frontmatter["useWhen"], serde_json::json!(["x", "y"]));
        assert_eq!(p.body, "본문");
    }

    #[test]
    fn 앞머리가_없으면_본문_전체를_돌려준다() {
        let p = parse_frontmatter("# 제목\n---\nx\n");
        assert!(p.frontmatter.is_empty());
        assert_eq!(p.body, "# 제목\n---\nx\n");
    }

    #[test]
    fn 엄격한_yaml이_실패하면_줄_단위로_줍는다() {
        let p = parse_frontmatter("---\nname: a\ndescription: x: y: [\n---\nb");
        assert_eq!(p.frontmatter["name"], "a");
        assert_eq!(p.frontmatter["description"], "x: y: [");
    }

    #[test]
    fn 스칼라_끝_쉼표는_지운_판으로_다시_읽는다() {
        let p = parse_frontmatter("---\nname: a\ndescription: \"quoted\",\n---\nb");
        assert_eq!(p.frontmatter["description"], "quoted");
    }

    #[test]
    fn 빈_앞머리는_빈_객체다() {
        let p = parse_frontmatter("---\n---\nb");
        assert!(p.frontmatter.is_empty());
        assert_eq!(p.body, "b");
    }

    #[test]
    fn html_주석을_지우고_bom_crlf를_정규화한다() {
        let p = parse_frontmatter("\u{feff}---\r\nname: a<!-- c -->b\r\n---\r\nx<!-- y -->z");
        assert_eq!(p.frontmatter["name"], "ab");
        assert_eq!(p.body, "xz");
    }
}

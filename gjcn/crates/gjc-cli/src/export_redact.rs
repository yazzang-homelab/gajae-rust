//! HTML 내보내기용 자격증명 가림. 원본 `utils/src/crash-redaction.ts`의 `redactCrashSecrets`·`isCredentialKey` 이식.
//!
//! 정규식 원문은 원본 모듈을 bun으로 실행해 덤프한 `export/redaction-patterns.json`에서 읽는다(손으로 옮기지 않는다).
//! 원본은 JS 정규식이라 `\s`(유니코드 공백 집합)·`.`(줄 종결자 제외)·`\b`(ASCII 단어 경계) 의미가 Rust와 다르므로
//! 로드할 때 같은 의미의 식으로 바꾼다. 룩비하인드·룩어헤드가 있어 `fancy-regex`를 쓴다.
//!
//! 차이: `i` 플래그는 유니코드 대소문자 접기를 따른다(JS 비유니코드 모드는 ASCII 쪽으로 접지 않는 `ſ`·`K`(켈빈) 등이
//! `s`·`k`에 걸리지 않는다). 실제 세션 텍스트에서는 나오지 않는 입력이다.

use fancy_regex::{Captures, Regex, RegexBuilder};
use serde_json::Value;
use std::sync::LazyLock;

const PATTERNS_JSON: &str = include_str!("../export/redaction-patterns.json");

/// JS `\s`와 같은 공백 집합(문자 클래스 안쪽 내용).
const JS_WS: &str = "\\t\\n\\x0B\\x0C\\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
/// JS `\b`: ASCII 단어 문자 기준 경계.
const WB: &str = "(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))";
const REDACTED: &str = "«redacted»";

fn is_js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
        || ('\u{2000}'..='\u{200a}').contains(&c)
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_ws)
}

/// JS 정규식 원문을 `fancy-regex`가 같은 뜻으로 읽는 식으로 바꾼다.
fn translate(src: &str) -> String {
    let mut out = String::with_capacity(src.len() + 64);
    let mut in_class = false;
    let mut it = src.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('s') if in_class => out.push_str(JS_WS),
                Some('s') => {
                    out.push('[');
                    out.push_str(JS_WS);
                    out.push(']');
                }
                Some('S') if !in_class => {
                    out.push_str("[^");
                    out.push_str(JS_WS);
                    out.push(']');
                }
                Some('b') if !in_class => out.push_str(WB),
                Some(n) => {
                    out.push('\\');
                    out.push(n);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                in_class = true;
                out.push(c);
                if it.peek() == Some(&'^') {
                    out.push('^');
                    it.next();
                }
                // 클래스 맨 앞의 `]`은 리터럴이다.
                if it.peek() == Some(&']') {
                    out.push_str("\\]");
                    it.next();
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            '.' if !in_class => out.push_str("[^\\n\\r\u{2028}\u{2029}]"),
            _ => out.push(c),
        }
    }
    out
}

fn compile(src: &str, flags: &str) -> Regex {
    let mut pattern = String::new();
    if flags.contains('i') {
        pattern.push_str("(?i)");
    }
    pattern.push_str(&translate(src));
    match RegexBuilder::new(&pattern).backtrack_limit(200_000_000).build() {
        Ok(r) => r,
        Err(e) => panic!("내보내기 가림 정규식을 컴파일하지 못했다: {e}"),
    }
}

/// 보조 식(원본 소스에 직접 적힌 정규식 리터럴). `\b`·`\s`는 `translate`가 바꾼다.
fn lit(src: &str, flags: &str) -> Regex {
    compile(src, flags)
}

struct Rules {
    key_suffix: Regex,
    camel_key_suffix: Regex,
    assignment_candidate: Regex,
    container_candidate: Regex,
    camel_candidate: Regex,
    auth_value: Regex,
    value: Regex,
    camel_value: Regex,
    escaped_backtick_value: Regex,
    camel_escaped_backtick_value: Regex,
    escaped_backtick_unclosed: Regex,
    camel_escaped_backtick_unclosed: Regex,
    container: Regex,
    camel_container: Regex,
    cookie: Regex,
    yaml: Regex,
    authz: Regex,
    placeholder: Regex,
    placeholder_boundary: Regex,
    simple: Vec<(Regex, &'static str)>,
    url_credential: Regex,
    session_id: Regex,
    session_id_pct: Regex,
    aws_secret: Regex,
    suffix_tail: Regex,
}

fn field(d: &Value, key: &str) -> (String, String) {
    let o = d.get(key).unwrap_or_else(|| panic!("redaction-patterns.json에 {key}가 없다"));
    let s = o.get("s").and_then(Value::as_str).unwrap_or_default().to_string();
    let f = o.get("f").and_then(Value::as_str).unwrap_or_default().to_string();
    (s, f)
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let d: Value = serde_json::from_str(PATTERNS_JSON).unwrap_or_else(|e| panic!("redaction-patterns.json 파싱 실패: {e}"));
    let re = |k: &str| {
        let (s, f) = field(&d, k);
        compile(&s, &f)
    };
    let st = |k: &str| field(&d, k).0;
    let assignment_prefix = st("assignmentPrefix");
    let camel_assignment_prefix = st("camelAssignmentPrefix");
    let container = compile(&format!("{assignment_prefix}(?=[\\[{{])"), "i");
    let camel_container = compile(&format!("{camel_assignment_prefix}(?=[\\[{{])"), "");
    // 원본 `\b` 패턴들. 모두 전역 치환이다.
    let simple: Vec<(Regex, &'static str)> = vec![
        (lit(r"(?<![A-Za-z0-9_-])(?:Bearer|Basic|Token)\s+[A-Za-z0-9._~+/=-]{8,}", "i"), "«redacted-auth»"),
        (lit(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b", ""), "«redacted-jwt»"),
        (lit(r"\bsk-[A-Za-z0-9_-]{8,}\b", ""), "«redacted-api-key»"),
        (lit(r"\bgh[opsur]_[A-Za-z0-9]{16,}\b", ""), "«redacted-github-token»"),
        (lit(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b", ""), "«redacted-github-token»"),
        (lit(r"\bxox[baprs]-[A-Za-z0-9-]{8,}\b", ""), "«redacted-slack-token»"),
        (lit(r"\bnpm_[A-Za-z0-9]{20,}\b", ""), "«redacted-npm-token»"),
        (lit(r"\bglpat-[A-Za-z0-9_-]{20,}\b", ""), "«redacted-gitlab-token»"),
        (lit(r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b", ""), "«redacted-api-key»"),
        (lit(r"\bhf_[A-Za-z0-9]{20,}\b", ""), "«redacted-api-key»"),
        (
            lit(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----", ""),
            "«redacted-private-key»",
        ),
        (lit(r"(?<![A-Za-z0-9_-])AIza[0-9A-Za-z_-]{35}(?![A-Za-z0-9_-])", ""), "«redacted-google-api-key»"),
    ];
    Rules {
        key_suffix: {
            let (s, f) = field(&d, "keySuffix");
            // `^…$`: JS `$`는 문자열 끝에만 걸린다. Rust `$`도 같다.
            compile(&s, &f)
        },
        camel_key_suffix: re("camelKeySuffix"),
        assignment_candidate: re("assignmentCandidatePattern"),
        container_candidate: re("containerCandidatePattern"),
        camel_candidate: re("camelAssignmentCandidatePattern"),
        auth_value: re("authValuePattern"),
        value: re("valuePattern"),
        camel_value: re("camelValuePattern"),
        escaped_backtick_value: re("escapedBacktickValuePattern"),
        camel_escaped_backtick_value: re("camelEscapedBacktickValuePattern"),
        escaped_backtick_unclosed: re("escapedBacktickUnclosedPattern"),
        camel_escaped_backtick_unclosed: re("camelEscapedBacktickUnclosedPattern"),
        container,
        camel_container,
        cookie: re("cookie"),
        yaml: re("yaml"),
        authz: re("authz"),
        placeholder: re("placeholder"),
        placeholder_boundary: re("placeholderBoundary"),
        simple,
        url_credential: lit(r"(^|[^A-Za-z0-9+.-])([a-z][a-z0-9+.-]*:\/\/)[^/\s?#]*@", "i"),
        session_id: lit(r#"(?<![A-Za-z0-9_])(["']?session(?:id|[_-]id)["']?\s*[=:]\s*["']?)[^\s"',;}\]]{8,}"#, "i"),
        session_id_pct: lit(r"(?<![A-Za-z0-9_%])(session(?:id|[_-]id)%3[Dd])[A-Za-z0-9._~%-]{8,}", "i"),
        aws_secret: lit(r"(?<![A-Za-z0-9/+])(?=[A-Za-z0-9/+]{0,39}[/+])[A-Za-z0-9/+]{40}(?![A-Za-z0-9/+])", ""),
        suffix_tail: lit(r"^(?:[):.]|\/?>)*$", ""),
    }
});

/// 전역 치환. 클로저가 빈 문자열이 아닌 치환을 돌려준다. 빈 매치는 한 글자 건너뛴다(JS 전역 치환과 같다).
fn replace_all(re: &Regex, text: &str, mut f: impl FnMut(&Captures<'_, str>) -> String) -> String {
    let mut out = String::new();
    let mut copied = 0usize;
    let mut pos = 0usize;
    while pos <= text.len() {
        let caps = match re.captures_from_pos(text, pos) {
            Ok(Some(c)) => c,
            _ => break,
        };
        let m = match caps.get(0) {
            Some(m) => m,
            None => break,
        };
        out.push_str(&text[copied..m.start()]);
        out.push_str(&f(&caps));
        copied = m.end();
        if m.end() == m.start() {
            let step = text[m.end()..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[m.end()..(m.end() + step).min(text.len())]);
            copied = (m.end() + step).min(text.len());
            pos = copied;
        } else {
            pos = m.end();
        }
    }
    if copied == 0 && out.is_empty() {
        return text.to_string();
    }
    out.push_str(&text[copied..]);
    out
}

fn is_match(re: &Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(false)
}

fn group<'a>(c: &Captures<'a, str>, i: usize) -> Option<&'a str> {
    c.get(i).map(|m| m.as_str())
}

pub fn is_credential_key(key: &str) -> bool {
    let r = &*RULES;
    is_match(&r.key_suffix, key) || is_match(&r.camel_key_suffix, key)
}

/// YAML 블록 스칼라 머리줄이면 들여쓰기 폭을 돌려준다.
fn parse_yaml_header(line: &str) -> Option<usize> {
    let r = &*RULES;
    let caps = r.yaml.captures(line).ok().flatten()?;
    let key = js_trim(group(&caps, 2).or_else(|| group(&caps, 3)).or_else(|| group(&caps, 4)).unwrap_or(""));
    if is_credential_key(key) { Some(group(&caps, 1).map_or(0, |s| s.chars().count())) } else { None }
}

fn line_bounds(text: &str, start: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    let newline = text[start..].find('\n').map(|i| i + start);
    let next_line_start = newline.map_or(text.len(), |n| n + 1);
    let mut content_end = newline.unwrap_or(text.len());
    if let Some(n) = newline
        && n > start
        && bytes[n - 1] == b'\r'
    {
        content_end -= 1;
    }
    (content_end, next_line_start)
}

fn redact_yaml_block_scalars(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::new();
    let mut copied_until = 0usize;
    let mut line_start = 0usize;
    while line_start < text.len() {
        let (content_end, next_line_start) = line_bounds(text, line_start);
        let Some(header_indent) = parse_yaml_header(&text[line_start..content_end]) else {
            line_start = next_line_start;
            continue;
        };
        output.push_str(&text[copied_until..next_line_start]);
        let mut body_line_start = next_line_start;
        let mut copied_body_until = body_line_start;
        while body_line_start < text.len() {
            let (body_content_end, body_next) = line_bounds(text, body_line_start);
            let mut indentation = 0usize;
            while body_line_start + indentation < body_content_end
                && matches!(bytes[body_line_start + indentation], b' ' | b'\t')
            {
                indentation += 1;
            }
            if body_line_start + indentation == body_content_end {
                body_line_start = body_next;
                continue;
            }
            if indentation <= header_indent {
                break;
            }
            output.push_str(&text[copied_body_until..body_line_start]);
            let mut body_text_end = body_content_end;
            while body_text_end > body_line_start + indentation && matches!(bytes[body_text_end - 1], b' ' | b'\t') {
                body_text_end -= 1;
            }
            output.push_str(&text[body_line_start..body_line_start + indentation]);
            output.push_str(REDACTED);
            output.push_str(&text[body_text_end..body_next]);
            copied_body_until = body_next;
            body_line_start = body_next;
        }
        output.push_str(&text[copied_body_until..body_line_start]);
        copied_until = body_line_start;
        line_start = body_line_start;
    }
    if copied_until == 0 {
        text.to_string()
    } else {
        output + &text[copied_until..]
    }
}

fn is_cookie_ws(c: Option<u8>) -> bool {
    matches!(c, Some(b' ' | b'\t'))
}

fn cookie_diagnostic_suffix(value: &str) -> &str {
    let b = value.as_bytes();
    let at = |i: usize| b.get(i).copied();
    let mut quote: Option<u8> = None;
    let mut index = 0usize;
    while index < b.len() {
        let c = b[index];
        if c == b'\\' {
            index += 2;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(c, b'\'' | b'"' | b'`') {
            quote = Some(c);
            index += 1;
            continue;
        }
        if !is_cookie_ws(Some(c)) {
            index += 1;
            continue;
        }
        let boundary = index;
        // JS for 루프의 `continue`는 index++ 를 거친다.
        while is_cookie_ws(at(index)) {
            index += 1;
        }
        if !at(index).is_some_and(|x| x.is_ascii_alphabetic()) {
            index += 1;
            continue;
        }
        while at(index).is_some_and(|x| x == b'_' || x == b'-' || x.is_ascii_alphanumeric()) {
            index += 1;
        }
        while is_cookie_ws(at(index)) {
            index += 1;
        }
        if !matches!(at(index), Some(b'=' | b':')) {
            index += 1;
            continue;
        }
        let mut previous = boundary as isize - 1;
        while previous >= 0 && is_cookie_ws(at(previous as usize)) {
            previous -= 1;
        }
        let prev = if previous >= 0 { at(previous as usize) } else { None };
        if !matches!(prev, Some(b';' | b',')) {
            return &value[boundary..];
        }
        index += 1;
    }
    ""
}

/// 컨테이너(`[`/`{`)의 끝 위치(바이트 오프셋, 닫는 문자 다음). 닫히지 않으면 줄 끝.
fn find_container_end(text: &str, start: usize) -> usize {
    let b = text.as_bytes();
    let mut closing: Vec<u8> = vec![if b[start] == b'[' { b']' } else { b'}' }];
    let escaped = find_escaped_quote_delimiter(text, start);
    let lf = text[start..].find('\n').map(|i| i + start);
    let cr = text[start..].find('\r').map(|i| i + start);
    let unclosed_end = match (lf, cr) {
        (None, None) => text.len(),
        (Some(a), None) | (None, Some(a)) => a,
        (Some(a), Some(c)) => a.min(c),
    };
    let mut quote: Option<u8> = None;
    let mut index = start + 1;
    while index < b.len() {
        let c = b[index];
        if c == b'\\' {
            let mut backslash_end = index;
            while b.get(backslash_end + 1) == Some(&b'\\') {
                backslash_end += 1;
            }
            let count = backslash_end - index + 1;
            let next = b.get(backslash_end + 1).copied();
            if let (Some((delim, n)), Some(nx)) = (escaped, next)
                && nx == delim
                && count == n
            {
                if quote.is_none() {
                    quote = Some(delim);
                } else if quote == Some(delim) {
                    quote = None;
                }
                index = backslash_end + 2;
                continue;
            }
            index = if next.is_some() && count % 2 == 1 { backslash_end + 2 } else { backslash_end + 1 };
            continue;
        }
        if quote.is_some() {
            if Some(c) == quote {
                quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(c, b'"' | b'\'' | b'`') {
            quote = Some(c);
            index += 1;
            continue;
        }
        if c == b'[' {
            closing.push(b']');
        } else if c == b'{' {
            closing.push(b'}');
        } else if Some(&c) == closing.last() {
            closing.pop();
            if closing.is_empty() {
                return index + 1;
            }
        }
        index += 1;
    }
    unclosed_end
}

fn find_escaped_quote_delimiter(text: &str, start: usize) -> Option<(u8, usize)> {
    let b = text.as_bytes();
    let mut closing: Vec<u8> = vec![if b[start] == b'[' { b']' } else { b'}' }];
    let mut index = start + 1;
    while index < b.len() {
        let c = b[index];
        if c == b'\\' {
            let mut backslash_end = index;
            while b.get(backslash_end + 1) == Some(&b'\\') {
                backslash_end += 1;
            }
            let count = backslash_end - index + 1;
            let next = b.get(backslash_end + 1).copied();
            if let Some(nx) = next
                && matches!(nx, b'"' | b'\'' | b'`')
                && count % 2 == 1
            {
                return Some((nx, count));
            }
            index = if next.is_some() && count % 2 == 1 { backslash_end + 2 } else { backslash_end + 1 };
            continue;
        }
        if matches!(c, b'"' | b'\'' | b'`') {
            return None;
        }
        if c == b'[' {
            closing.push(b']');
        } else if c == b'{' {
            closing.push(b'}');
        } else if Some(&c) == closing.last() {
            closing.pop();
            if closing.is_empty() {
                return None;
            }
        }
        index += 1;
    }
    None
}

fn redact_containers_with(text: &str, assignment: &Regex) -> String {
    let rules = &*RULES;
    let mut output = String::new();
    let mut copied_until = 0usize;
    let mut pos = 0usize;
    while pos <= text.len() {
        let Ok(Some(caps)) = assignment.captures_from_pos(text, pos) else { break };
        let Some(m) = caps.get(0) else { break };
        let container_start = m.end();
        pos = container_start;
        if container_start < copied_until {
            continue;
        }
        let container_end = find_container_end(text, container_start);
        let container = &text[container_start..container_end];
        if container.ends_with(']')
            && is_match(&rules.placeholder, container)
            && is_match(&rules.placeholder_boundary, &text[container_end..])
        {
            pos = container_end;
            continue;
        }
        output.push_str(&text[copied_until..container_start]);
        output.push_str(REDACTED);
        copied_until = container_end;
        pos = container_end;
    }
    if copied_until == 0 { text.to_string() } else { output + &text[copied_until..] }
}

fn redact_credential_containers(text: &str) -> String {
    let r = &*RULES;
    if !is_match(&r.container_candidate, text) {
        return text.to_string();
    }
    redact_containers_with(&redact_containers_with(text, &r.container), &r.camel_container)
}

/// `valuePattern` 치환 콜백(원본 `redactCredentialValue`). 그룹: 1 접두, 2~4 `\"`, 5~7 `"`, 8~10 `\'`, 11~13 `'`,
/// 14~16 백틱, 17~18·19~20·21~22·23~24·25~26 닫히지 않은 값(`\"`·`"`·`\'`·`'`·백틱).
fn redact_credential_value(caps: &Captures<'_, str>) -> String {
    let r = &*RULES;
    let whole = group(caps, 0).unwrap_or("");
    if parse_yaml_header(whole).is_some() {
        return whole.to_string();
    }
    let prefix = group(caps, 1).unwrap_or("");
    let g = |i: usize| group(caps, i);
    let first = |ids: &[usize]| ids.iter().find_map(|&i| g(i));
    let value = first(&[3, 6, 9, 12, 15, 18, 20, 22, 24, 26]).unwrap_or_else(|| whole.get(prefix.len()..).unwrap_or(""));
    let open = first(&[2, 5, 8, 11, 14, 17, 19, 21, 23, 25]).unwrap_or("");
    let close = first(&[4, 7, 10, 13, 16]).unwrap_or("");
    let consumed = prefix.len() + open.len() + value.len() + close.len();
    let suffix = whole.get(consumed..).unwrap_or("");
    if is_match(&r.placeholder, js_trim(value)) && is_match(&r.suffix_tail, suffix) {
        return whole.to_string();
    }
    for (o, v, c) in [(2, 3, 4), (5, 6, 7), (8, 9, 10), (11, 12, 13), (14, 15, 16)] {
        if let (Some(open), Some(_), Some(close)) = (g(o), g(v), g(c)) {
            return format!("{prefix}{open}{REDACTED}{close}");
        }
    }
    for (o, v) in [(17, 18), (19, 20), (21, 22), (23, 24), (25, 26)] {
        if let (Some(open), Some(_)) = (g(o), g(v)) {
            return format!("{prefix}{open}{REDACTED}");
        }
    }
    format!("{prefix}{REDACTED}")
}

pub fn redact_crash_secrets(text: &str) -> String {
    let r = &*RULES;
    let mut s = redact_credential_containers(text);
    s = redact_yaml_block_scalars(&s);
    // 목록 순서가 원본 순서다: auth, jwt, sk, gh, github_pat, xox, npm, glpat, stripe, hf, PEM, AIza, URL, AWS id.
    for (re, replacement) in &r.simple {
        s = replace_all(re, &s, |_| (*replacement).to_string());
    }
    s = replace_all(&r.url_credential, &s, |c| {
        format!("{}{}«redacted-url-credential»@", group(c, 1).unwrap_or(""), group(c, 2).unwrap_or(""))
    });
    static AWS_ID: LazyLock<Regex> = LazyLock::new(|| lit(r"\b(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}\b", ""));
    s = replace_all(&AWS_ID, &s, |_| "«redacted-aws-key»".to_string());
    s = replace_all(&r.cookie, &s, |c| {
        let whole = group(c, 0).unwrap_or("");
        if parse_yaml_header(whole).is_none() {
            format!("{}{REDACTED}{}", group(c, 1).unwrap_or(""), cookie_diagnostic_suffix(group(c, 2).unwrap_or("")))
        } else {
            whole.to_string()
        }
    });
    s = replace_all(&r.auth_value, &s, |c| format!("{}{REDACTED}", group(c, 1).unwrap_or("")));
    s = replace_all(&r.authz, &s, |c| {
        let whole = group(c, 0).unwrap_or("");
        if parse_yaml_header(whole).is_none() { format!("{}{REDACTED}", group(c, 1).unwrap_or("")) } else { whole.to_string() }
    });
    let quoted = |c: &Captures<'_, str>| format!("{}{}{REDACTED}{}", group(c, 1).unwrap_or(""), group(c, 2).unwrap_or(""), group(c, 4).unwrap_or(""));
    let unclosed = |c: &Captures<'_, str>| format!("{}{}{REDACTED}", group(c, 1).unwrap_or(""), group(c, 2).unwrap_or(""));
    if is_match(&r.assignment_candidate, &s) {
        s = replace_all(&r.escaped_backtick_value, &s, quoted);
        s = replace_all(&r.escaped_backtick_unclosed, &s, unclosed);
        s = replace_all(&r.value, &s, redact_credential_value);
    }
    if is_match(&r.camel_candidate, &s) {
        s = replace_all(&r.camel_escaped_backtick_value, &s, quoted);
        s = replace_all(&r.camel_escaped_backtick_unclosed, &s, unclosed);
        s = replace_all(&r.camel_value, &s, redact_credential_value);
    }
    s = replace_all(&r.session_id, &s, |c| format!("{}{REDACTED}", group(c, 1).unwrap_or("")));
    s = replace_all(&r.session_id_pct, &s, |c| format!("{}{REDACTED}", group(c, 1).unwrap_or("")));
    replace_all(&r.aws_secret, &s, |_| "«redacted-aws-key»".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 자격증명_키_판별() {
        assert!(is_credential_key("api_key"));
        assert!(is_credential_key("accessToken"));
        assert!(is_credential_key("OPENAI_API_KEY"));
        assert!(!is_credential_key("name"));
    }

    #[test]
    fn 값_가림() {
        assert_eq!(redact_crash_secrets("api_key=abc123 next"), "api_key=«redacted»");
        assert_eq!(redact_crash_secrets(r#"{"password":"hunter2"}"#), r#"{"password":"«redacted»"}"#);
        assert_eq!(redact_crash_secrets("Bearer abcdefghijkl"), "«redacted-auth»");
        assert_eq!(redact_crash_secrets("한글sk-abcdefgh12 끝"), "한글«redacted-api-key» 끝");
        assert_eq!(redact_crash_secrets("보통 문장입니다"), "보통 문장입니다");
    }

    #[test]
    fn url_사용자정보_가림() {
        assert_eq!(redact_crash_secrets("https://u:p@host/x"), "https://«redacted-url-credential»@host/x");
    }
}

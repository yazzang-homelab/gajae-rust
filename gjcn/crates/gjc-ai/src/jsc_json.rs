//! JavaScriptCore `JSON.parse`가 내는 오류 문구 재현. 원본(Bun)은 SSE `data:` 줄을 SDK 안에서 `JSON.parse`로 읽고,
//! 실패하면 그 `SyntaxError` 문구(`JSON Parse error: Expected '}'` 등)가 그대로 턴의 오류 문구가 된다.
//!
//! 문법 검사는 serde가 하고, 이 모듈은 실패한 입력에 대해 JSC `LiteralParser`가 어디서 어떤 말로 멈추는지만 다시 걷는다.
//! 규칙은 원본 바이너리를 `BUN_BE_BUN=1`로 띄워 잰 140여 입력에 맞췄다(이 파일 시험).

/// JSC 어휘 단위.
#[derive(Debug, Clone, PartialEq)]
enum Tok {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    /// JSC 어휘기는 JSON 밖의 구두점 `( ) . = ;`도 단위로 읽는다(값 자리에서 `Unexpected token`이 된다).
    Punct(char),
    Str,
    Num,
    /// `true`·`false`·`null`(접두가 맞으면 거기서 끊는다: `truex`는 `true` 뒤에 `x`).
    Lit,
    Ident(String),
    End,
}

/// JSC는 UTF-16 단위로 읽는다(`\u` 뒤 4자·모르는 글자 표시가 단위 기준이다).
struct Lexer {
    units: Vec<u16>,
    pos: usize,
}

type Lexed = Result<Tok, String>;

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c == '$'
}

fn is_ident_part(c: char) -> bool {
    is_ident_start(c) || c.is_ascii_digit()
}

/// 단위 하나를 글자로. 서로게이트 반쪽은 출력 때 대체 문자가 된다.
fn unit_char(u: u16) -> char {
    char::from_u32(u32::from(u)).unwrap_or('\u{FFFD}')
}

impl Lexer {
    fn new(src: &str) -> Self {
        Self { units: src.encode_utf16().collect(), pos: 0 }
    }

    fn peek(&self, off: usize) -> Option<char> {
        self.units.get(self.pos + off).copied().map(unit_char)
    }

    fn text(&self, from: usize, to: usize) -> String {
        String::from_utf16_lossy(&self.units[from..to.min(self.units.len())])
    }

    fn next(&mut self) -> Lexed {
        while matches!(self.peek(0), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
        let Some(c) = self.peek(0) else { return Ok(Tok::End) };
        let single = match c {
            '{' => Some(Tok::LBrace),
            '}' => Some(Tok::RBrace),
            '[' => Some(Tok::LBracket),
            ']' => Some(Tok::RBracket),
            ',' => Some(Tok::Comma),
            ':' => Some(Tok::Colon),
            '(' | ')' | '.' | '=' | ';' => Some(Tok::Punct(c)),
            _ => None,
        };
        if let Some(t) = single {
            self.pos += 1;
            return Ok(t);
        }
        match c {
            '"' => self.string(),
            '\'' => Err("Single quotes (') are not allowed in JSON".into()),
            '-' | '0'..='9' => self.number(),
            c if is_ident_start(c) => {
                for word in ["true", "false", "null"] {
                    if self.units[self.pos..].iter().take(word.len()).copied().eq(word.encode_utf16()) {
                        self.pos += word.len();
                        return Ok(Tok::Lit);
                    }
                }
                let start = self.pos;
                while self.peek(0).is_some_and(is_ident_part) {
                    self.pos += 1;
                }
                Ok(Tok::Ident(self.text(start, self.pos)))
            }
            c => Err(format!("Unrecognized token '{c}'")),
        }
    }

    fn string(&mut self) -> Lexed {
        self.pos += 1;
        loop {
            let Some(c) = self.peek(0) else { return Err("Unterminated string".into()) };
            match c {
                '"' => {
                    self.pos += 1;
                    return Ok(Tok::Str);
                }
                c if (c as u32) < 0x20 => return Err("Unterminated string".into()),
                '\\' => {
                    let Some(e) = self.peek(1) else { return Err("Unterminated string".into()) };
                    match e {
                        '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => self.pos += 2,
                        'u' => {
                            let start = self.pos + 2;
                            if self.units.len() < start + 4 {
                                return Err("\\u must be followed by 4 hex digits".into());
                            }
                            if !self.units[start..start + 4].iter().all(|u| unit_char(*u).is_ascii_hexdigit()) {
                                return Err(format!("\"\\u{}\" is not a valid unicode escape", self.text(start, start + 4)));
                            }
                            self.pos += 6;
                        }
                        e => return Err(format!("Invalid escape character {e}")),
                    }
                }
                _ => self.pos += 1,
            }
        }
    }

    fn number(&mut self) -> Lexed {
        if self.peek(0) == Some('-') {
            self.pos += 1;
        }
        match self.peek(0) {
            Some('0') => self.pos += 1,
            Some('1'..='9') => {
                while self.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err("Invalid number".into()),
        }
        if self.peek(0) == Some('.') {
            self.pos += 1;
            if !self.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                return Err("Invalid digits after decimal point".into());
            }
            while self.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        // 지수는 숫자가 뒤따를 때만 먹는다(`1e`·`1e-`는 `1` 뒤에 남은 글자가 된다).
        if matches!(self.peek(0), Some('e' | 'E')) {
            let sign = usize::from(matches!(self.peek(1), Some('+' | '-')));
            if self.peek(1 + sign).is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1 + sign;
                while self.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
        }
        Ok(Tok::Num)
    }
}

fn token_text(t: &Tok) -> String {
    match t {
        Tok::LBrace => "{".into(),
        Tok::RBrace => "}".into(),
        Tok::LBracket => "[".into(),
        Tok::RBracket => "]".into(),
        Tok::Comma => ",".into(),
        Tok::Colon => ":".into(),
        Tok::Punct(c) => c.to_string(),
        _ => String::new(),
    }
}

struct Parser {
    lx: Lexer,
}

impl Parser {
    /// 값 하나. `tok`은 이미 읽은 첫 단위다.
    fn value(&mut self, tok: Tok) -> Result<(), String> {
        match tok {
            Tok::Str | Tok::Num | Tok::Lit => Ok(()),
            Tok::LBracket => self.array(),
            Tok::LBrace => self.object(),
            Tok::End => Err("Unexpected EOF".into()),
            Tok::Ident(name) => Err(format!("Unexpected identifier \"{name}\"")),
            t => Err(format!("Unexpected token '{}'", token_text(&t))),
        }
    }

    fn array(&mut self) -> Result<(), String> {
        let mut tok = self.lx.next()?;
        if tok == Tok::RBracket {
            return Ok(());
        }
        loop {
            self.value(tok)?;
            match self.lx.next()? {
                Tok::RBracket => return Ok(()),
                Tok::Comma => {
                    tok = self.lx.next()?;
                    if tok == Tok::RBracket {
                        return Err("Unexpected comma at the end of array expression".into());
                    }
                }
                _ => return Err("Expected ']'".into()),
            }
        }
    }

    fn object(&mut self) -> Result<(), String> {
        match self.lx.next()? {
            Tok::RBrace => return Ok(()),
            Tok::Str => {}
            _ => return Err("Expected '}'".into()),
        }
        loop {
            if self.lx.next()? != Tok::Colon {
                return Err("Expected ':' before value in object property definition".into());
            }
            let tok = self.lx.next()?;
            self.value(tok)?;
            match self.lx.next()? {
                Tok::RBrace => return Ok(()),
                Tok::Comma => {
                    if self.lx.next()? != Tok::Str {
                        return Err("Property name must be a string literal".into());
                    }
                }
                _ => return Err("Expected '}'".into()),
            }
        }
    }
}

/// `text`를 JSC `JSON.parse`가 거절하면 그 오류 문구(`JSON Parse error: …`)를, 받아들이면 `None`을 돌려준다.
pub fn parse_error(text: &str) -> Option<String> {
    let mut p = Parser { lx: Lexer::new(text) };
    let result = p.lx.next().and_then(|first| p.value(first)).and_then(|()| match p.lx.next()? {
        Tok::End => Ok(()),
        _ => Err("Unable to parse JSON string".into()),
    });
    result.err().map(|m| format!("JSON Parse error: {m}"))
}

/// SSE `data:`를 JSON으로 읽지 못했을 때의 턴 오류 문구. JSC가 받아들이는 입력(serde만 거절하는 외톨이 서로게이트 등)은
/// 원래 문구를 쓴다.
pub(crate) fn sse_parse_failure(data: &str) -> String {
    parse_error(data).unwrap_or_else(|| format!("Could not parse message into JSON:{data}"))
}

/// 원본 `repairJson`(ai/src/utils/json-parse.ts): 문자열 안의 잘못된 역슬래시 이스케이프는 역슬래시를 겹치고,
/// 날 제어 문자는 이스케이프로 바꾼다. 문자열 밖과 끊긴 꼬리는 그대로 둔다. 바뀐 것이 없으면 `None`.
pub(crate) fn repair_json(json: &str) -> Option<String> {
    let b = json.as_bytes();
    let mut out = String::new();
    let mut last = 0usize;
    let mut in_string = false;
    let mut i = 0usize;
    // 보는 문자는 모두 ASCII라 바이트로 걸어도 UTF-16 단위로 걷는 원본과 같다.
    while i < b.len() {
        let c = b[i];
        if !in_string {
            if c == b'"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_string = false;
                i += 1;
            }
            b'\\' => {
                let next = b.get(i + 1).copied();
                let valid = match next {
                    Some(b'u') => b.get(i + 2..i + 6).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)),
                    Some(n) => matches!(n, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't'),
                    None => false,
                };
                if valid {
                    i += if next == Some(b'u') { 6 } else { 2 };
                } else {
                    // 역슬래시만 겹치고 그 뒤는 다시 본다.
                    out.push_str(&json[last..i]);
                    out.push_str("\\\\");
                    last = i + 1;
                    i += 1;
                }
            }
            c if c < 0x20 => {
                out.push_str(&json[last..i]);
                match c {
                    0x08 => out.push_str("\\b"),
                    0x09 => out.push_str("\\t"),
                    0x0a => out.push_str("\\n"),
                    0x0c => out.push_str("\\f"),
                    0x0d => out.push_str("\\r"),
                    _ => out.push_str(&format!("\\u{c:04x}")),
                }
                last = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if last == 0 && out.is_empty() {
        return None;
    }
    out.push_str(&json[last..]);
    Some(out)
}

/// Bun `console.error(prefix, lines)`가 문자열 배열을 찍는 모양(ConsoleObject `print_array`).
/// 줄 길이 추정치가 80을 넘으면 쉼표 뒤에서 줄을 바꾸고, 원소가 10개를 넘으면 `[` 뒤에서 바로 줄을 바꾼다.
/// 문자열은 길이를 UTF-16 단위로 세며, Latin-1 밖 문자가 있으면 JSON 문자열 길이를 한 번 더 센다(Bun의 UTF-16 경로).
/// 무작위 배열 1600개를 원본 바이너리 출력과 맞췄다.
pub(crate) fn bun_inspect_strings(prefix: &str, items: &[String]) -> String {
    fn quote(s: &str) -> String {
        let mut q = String::with_capacity(s.len() + 2);
        q.push('"');
        for ch in s.chars() {
            match ch {
                '"' => q.push_str("\\\""),
                '\\' => q.push_str("\\\\"),
                '\u{8}' => q.push_str("\\b"),
                '\u{c}' => q.push_str("\\f"),
                '\n' => q.push_str("\\n"),
                '\r' => q.push_str("\\r"),
                '\t' => q.push_str("\\t"),
                c if (c as u32) < 0x20 => q.push_str(&format!("\\u{:04x}", c as u32)),
                c => q.push(c),
            }
        }
        q.push('"');
        q
    }
    fn est_len(s: &str, quoted: &str) -> usize {
        let u16_len = |t: &str| t.encode_utf16().count();
        if s.chars().all(|c| (c as u32) < 0x100) { u16_len(s) } else { u16_len(s) + u16_len(quoted) }
    }
    let mut out = format!("{prefix} ");
    let Some((first, rest)) = items.split_first() else {
        out.push_str("[]");
        return out;
    };
    let mut est = prefix.len() + 2;
    let mut broke = items.len() > 10;
    if est > 80 {
        broke = true;
    }
    if broke {
        out.push_str("[\n  ");
        est = 3;
    } else {
        out.push_str("[ ");
        est += 2;
    }
    let q = quote(first);
    est += est_len(first, &q);
    out.push_str(&q);
    for (n, item) in rest.iter().enumerate() {
        if n + 1 >= 100 {
            out.push_str(&format!(",\n  ... {} more items", items.len() - 100));
            break;
        }
        est += 1;
        if est > 80 {
            out.push_str(",\n  ");
            est = 2;
            broke = true;
        } else {
            out.push_str(", ");
            est += 1;
        }
        let q = quote(item);
        est += est_len(item, &q);
        out.push_str(&q);
    }
    out.push_str(if broke { "\n]" } else { " ]" });
    out
}

#[cfg(test)]
mod tests {
    use super::{bun_inspect_strings, parse_error, repair_json};

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    /// 원본 바이너리로 잰 `console.error("From chunk:", 배열)` 출력.
    #[test]
    fn bun_배열_출력과_같다() {
        let p = "From chunk:";
        assert_eq!(bun_inspect_strings(p, &[]), "From chunk: []");
        assert_eq!(bun_inspect_strings(p, &v(&["data: {not json"])), "From chunk: [ \"data: {not json\" ]");
        assert_eq!(bun_inspect_strings(p, &v(&[": c", "event: a", "data: {\"a\":1}"])), "From chunk: [ \": c\", \"event: a\", \"data: {\\\"a\\\":1}\" ]");
        let y = |n: usize| format!("data: {}", "y".repeat(n - 6));
        assert_eq!(bun_inspect_strings(p, &[y(64), "ab".into()]), format!("From chunk: [ \"{}\", \"ab\" ]", y(64)));
        assert_eq!(bun_inspect_strings(p, &[y(65), "ab".into()]), format!("From chunk: [ \"{}\",\n  \"ab\"\n]", y(65)));
        assert_eq!(bun_inspect_strings(p, &[y(100)]), format!("From chunk: [ \"{}\" ]", y(100)));
        let many: Vec<String> = (0..11).map(|i| format!("d{i}")).collect();
        assert_eq!(bun_inspect_strings(p, &many), "From chunk: [\n  \"d0\", \"d1\", \"d2\", \"d3\", \"d4\", \"d5\", \"d6\", \"d7\", \"d8\", \"d9\", \"d10\"\n]");
        let lots: Vec<String> = (0..103).map(|i| format!("d{i}")).collect();
        assert!(bun_inspect_strings(p, &lots).ends_with("\"d98\", \"d99\",\n  ... 3 more items\n]"));
        assert_eq!(bun_inspect_strings(p, &v(&["\r\n\u{8}\u{c}\u{b}\0\u{7f}"])), "From chunk: [ \"\\r\\n\\b\\f\\u000b\\u0000\u{7f}\" ]");
    }

    /// 원본 `repairJson` 동작.
    #[test]
    fn repair_json은_문자열_안만_고친다() {
        assert_eq!(repair_json("{\"a\":1}"), None);
        assert_eq!(repair_json("{\"a\":\"\\x\"}").as_deref(), Some("{\"a\":\"\\\\x\"}"));
        assert_eq!(repair_json("{\"a\":\"x\ty\"}").as_deref(), Some("{\"a\":\"x\\ty\"}"));
        assert_eq!(repair_json("{\"a\":\"\\u12\"}").as_deref(), Some("{\"a\":\"\\\\u12\"}"));
        assert_eq!(repair_json("{\"a\":\"\\u00e9\\n\"}"), None);
        assert_eq!(repair_json("{\"a\":\"ab\\"), Some("{\"a\":\"ab\\\\".to_string()));
        assert_eq!(repair_json("\t{}"), None, "문자열 밖 제어 문자는 그대로");
        assert_eq!(repair_json("{\"a\":\"\u{1}\"}").as_deref(), Some("{\"a\":\"\\u0001\"}"));
    }

    /// 원본 바이너리(`BUN_BE_BUN=1 gjc-0.20.0`)로 잰 `JSON.parse` 오류 문구.
    #[test]
    fn jsc_문구와_같다() {
        let cases: &[(&str, Option<&str>)] = &[
            ("{not json", Some("Expected '}'")),
            ("{", Some("Expected '}'")),
            ("[1,", Some("Unexpected EOF")),
            ("tru", Some("Unexpected identifier \"tru\"")),
            ("{\"a\":1,}", Some("Property name must be a string literal")),
            ("", Some("Unexpected EOF")),
            ("\"abc", Some("Unterminated string")),
            ("{\"a\" 1}", Some("Expected ':' before value in object property definition")),
            ("[1 2]", Some("Expected ']'")),
            ("1.", Some("Invalid digits after decimal point")),
            ("-", Some("Invalid number")),
            ("{\"a\":}", Some("Unexpected token '}'")),
            ("\"\\x\"", Some("Invalid escape character x")),
            ("01", Some("Unable to parse JSON string")),
            ("x", Some("Unexpected identifier \"x\"")),
            ("@", Some("Unrecognized token '@'")),
            ("]", Some("Unexpected token ']'")),
            (":", Some("Unexpected token ':'")),
            ("{]", Some("Expected '}'")),
            ("[}", Some("Unexpected token '}'")),
            ("{\"a\"", Some("Expected ':' before value in object property definition")),
            ("{\"a\":", Some("Unexpected EOF")),
            ("{\"a\":1", Some("Expected '}'")),
            ("{\"a\":1 \"b\":2}", Some("Expected '}'")),
            ("[1,]", Some("Unexpected comma at the end of array expression")),
            ("[,1]", Some("Unexpected token ','")),
            ("{,}", Some("Expected '}'")),
            ("{\"a\":1,", Some("Property name must be a string literal")),
            ("\"\\u12\"", Some("\\u must be followed by 4 hex digits")),
            ("\"\\u12g4\"", Some("\"\\u12g4\" is not a valid unicode escape")),
            ("\"a\nb\"", Some("Unterminated string")),
            ("1e", Some("Unable to parse JSON string")),
            ("1.5e-", Some("Unable to parse JSON string")),
            ("--1", Some("Invalid number")),
            ("+1", Some("Unrecognized token '+'")),
            (".5", Some("Unexpected token '.'")),
            ("1.2.3", Some("Unable to parse JSON string")),
            ("Infinity", Some("Unexpected identifier \"Infinity\"")),
            ("truex", Some("Unable to parse JSON string")),
            ("[true", Some("Expected ']'")),
            ("{'a':1}", Some("Single quotes (') are not allowed in JSON")),
            ("\"abc\\", Some("Unterminated string")),
            ("{\"a\":1}}", Some("Unable to parse JSON string")),
            (" ", Some("Unexpected EOF")),
            ("{\"__proto__\":1}", None),
            ("{\"a\":{\"b\":1]}", Some("Expected '}'")),
            ("\u{0}", Some("Unrecognized token '\u{0}'")),
            ("\"\u{1}\"", Some("Unterminated string")),
            ("é", Some("Unrecognized token 'é'")),
            ("{a}", Some("Expected '}'")),
            ("[1e5,1E-3,-0]", None),
            ("-0.", Some("Invalid digits after decimal point")),
            ("1e5.5", Some("Unable to parse JSON string")),
            ("[01]", Some("Expected ']'")),
            ("{\"a\":01}", Some("Expected '}'")),
            ("1 @", Some("Unrecognized token '@'")),
            ("1 \"abc", Some("Unterminated string")),
            ("[1 @]", Some("Unrecognized token '@'")),
            ("{\"a\" @}", Some("Unrecognized token '@'")),
            ("\"\\u12\"abc\"", Some("\"\\u12\"a\" is not a valid unicode escape")),
            ("\"\\u\"", Some("\\u must be followed by 4 hex digits")),
            ("\"\\u12345\"", None),
            ("a_b$c", Some("Unexpected identifier \"a_b$c\"")),
            ("tr ue", Some("Unexpected identifier \"tr\"")),
            ("-.5", Some("Invalid number")),
            ("1.e", Some("Invalid digits after decimal point")),
            ("1E+5", None),
            ("{\"a\":-}", Some("Invalid number")),
            ("\"\\'\"", Some("Invalid escape character '")),
            ("\"\u{7f}\"", None),
            ("\u{a0}", Some("Unrecognized token '\u{a0}'")),
            ("\u{feff}1", Some("Unrecognized token '\u{feff}'")),
            ("\r\n1\t", None),
            ("{\"a\":[}", Some("Unexpected token '}'")),
            ("[[[", Some("Unexpected EOF")),
            ("{{", Some("Expected '}'")),
            ("[{\"a\":1},]", Some("Unexpected comma at the end of array expression")),
            ("{\"a\":1,\"b\"}", Some("Expected ':' before value in object property definition")),
            ("{\"a\":1,,}", Some("Property name must be a string literal")),
            ("1,2", Some("Unable to parse JSON string")),
            ("\"\\uD800\"", None),
            ("(", Some("Unexpected token '('")),
            (";", Some("Unexpected token ';'")),
            ("1 .", Some("Unable to parse JSON string")),
            ("[.]", Some("Unexpected token '.'")),
            ("[1 ;]", Some("Expected ']'")),
            ("{\"a\":(}", Some("Unexpected token '('")),
            ("{\"a\" =}", Some("Expected ':' before value in object property definition")),
            ("\\", Some("Unrecognized token '\\'")),
            ("\"\\é\"", Some("Invalid escape character é")),
            ("😀", Some("Unrecognized token '\u{FFFD}'")),
            ("\"\\u😀😀😀😀\"", Some("\"\\u😀😀\" is not a valid unicode escape")),
        ];
        for (input, want) in cases {
            let want = want.map(|m| format!("JSON Parse error: {m}"));
            assert_eq!(parse_error(input), want, "{input:?}");
        }
    }
}

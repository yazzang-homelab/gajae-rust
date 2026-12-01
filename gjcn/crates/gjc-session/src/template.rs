//! 원본 `packages/utils/src/prompt.ts`의 Handlebars 템플릿 렌더러와 `format()`의 부분 구현.
//!
//! 지원: `{{path}}`(noEscape), `{{#if}}`/`{{#unless}}`/`{{#each}}`/`{{#list}}`/`{{#has}}`/`{{#ifAny}}`/
//! `{{#ifAll}}`/`{{#when}}`/`{{else}}`, 서브식 `(includes …)`/`(not …)`, 인라인 헬퍼
//! `join`/`default`/`len`/`add`/`sub`/`pluralize`/`escapeXml`/`jsonStringify`/`includes`/`not`,
//! 주석 `{{! … }}`, 독립 줄 블록 태그의 공백 제거, 렌더 후 `format()`(빈 줄 정리·표 압축).
//!
//! `arg`(명령 템플릿의 `{{arg N}}`)도 둔다.
//!
//! 미구현: `{{#table}}`/`{{#codeblock}}`/`{{#xml}}` 헬퍼, 파셜, `../` 부모 컨텍스트,
//! `{{else if …}}` 체인, `format()`의 ASCII 기호 치환·RFC 2119 정규화 옵션. 쓰면 렌더 오류로 알린다.

use serde_json::Value;
use std::borrow::Cow;

#[derive(Debug, Clone)]
enum Expr {
    Path(String),
    Str(String),
    Num(f64),
    Bool(bool),
    Sub(String, Vec<Expr>),
}

#[derive(Debug)]
enum Node {
    Text(String),
    Mustache(Expr),
    Block { helper: String, params: Vec<Expr>, hash: Vec<(String, Expr)>, body: Vec<Node>, inverse: Vec<Node> },
}

#[derive(Debug)]
enum Tag {
    Open(String, Vec<Expr>, Vec<(String, Expr)>),
    Close(String),
    Else,
    Comment,
    Mustache(Expr),
}

#[derive(Debug)]
enum Tok {
    Text(String),
    Tag(Tag),
}

/// 컴파일된 템플릿.
#[derive(Debug)]
pub struct Template {
    nodes: Vec<Node>,
}

// ───────────────────────── 파서 ─────────────────────────

fn split_exprs(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            cur.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth = depth.checked_sub(1).ok_or_else(|| format!("괄호가 맞지 않습니다: {s}"))?;
                cur.push(c);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if quote.is_some() || depth != 0 {
        return Err(format!("닫히지 않은 따옴표나 괄호: {s}"));
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

fn unescape_str(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            // Handlebars 문자열 리터럴은 `\"`만 벗기고 `\n` 같은 나머지는 그대로 둔다.
            match chars.clone().next() {
                Some(n) if n == '"' || n == '\'' => {
                    out.push(n);
                    chars.next();
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_atom(tok: &str) -> Result<Expr, String> {
    if let Some(inner) = tok.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        let parts = split_exprs(inner)?;
        let mut it = parts.into_iter();
        let name = it.next().ok_or_else(|| "빈 서브식".to_string())?;
        let args = it.map(|p| parse_atom(&p)).collect::<Result<Vec<_>, _>>()?;
        return Ok(Expr::Sub(name, args));
    }
    let bytes = tok.as_bytes();
    if let (Some(&f), Some(&l)) = (bytes.first(), bytes.last())
        && tok.len() >= 2 && (f == b'"' || f == b'\'') && f == l {
            return Ok(Expr::Str(unescape_str(tok.get(1..tok.len() - 1).unwrap_or(""))));
        }
    if tok == "true" {
        return Ok(Expr::Bool(true));
    }
    if tok == "false" {
        return Ok(Expr::Bool(false));
    }
    if tok.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        && let Ok(n) = tok.parse::<f64>() {
            return Ok(Expr::Num(n));
        }
    if tok.contains("../") {
        return Err(format!("부모 컨텍스트 경로는 지원하지 않습니다: {tok}"));
    }
    Ok(Expr::Path(tok.to_string()))
}

fn split_hash(tok: &str) -> Option<(&str, &str)> {
    // `key=value` (따옴표·괄호로 시작하지 않는 토큰에서만).
    if tok.starts_with(['"', '\'', '(']) {
        return None;
    }
    let (k, v) = tok.split_once('=')?;
    if k.is_empty() || k.contains(['"', '\'', '(', ' ']) {
        return None;
    }
    Some((k, v))
}

fn parse_call(inner: &str) -> Result<(String, Vec<Expr>, Vec<(String, Expr)>), String> {
    let parts = split_exprs(inner)?;
    let mut it = parts.into_iter();
    let name = it.next().ok_or_else(|| "빈 태그".to_string())?;
    let mut params = Vec::new();
    let mut hash = Vec::new();
    for p in it {
        if let Some((k, v)) = split_hash(&p) {
            hash.push((k.to_string(), parse_atom(v)?));
        } else {
            params.push(parse_atom(&p)?);
        }
    }
    Ok((name, params, hash))
}

fn is_ws_inline(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let mut toks = Vec::new();
    let mut text_start = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = src.get(pos..).and_then(|s| s.find("{{")) {
        let s = pos + rel;
        let (inner_start, close_pat) = if src.get(s..).is_some_and(|t| t.starts_with("{{!--")) {
            (s + 5, "--}}")
        } else {
            (s + 2, "}}")
        };
        let close_rel = src
            .get(inner_start..)
            .and_then(|t| t.find(close_pat))
            .ok_or_else(|| format!("닫히지 않은 태그: {}", src.get(s..(s + 40).min(src.len())).unwrap_or("")))?;
        let inner = src.get(inner_start..inner_start + close_rel).unwrap_or("").trim();
        let e = inner_start + close_rel + close_pat.len();
        let tag = if close_pat == "--}}" || inner.starts_with('!') {
            Tag::Comment
        } else if let Some(rest) = inner.strip_prefix('#') {
            let (name, params, hash) = parse_call(rest.trim())?;
            Tag::Open(name, params, hash)
        } else if let Some(rest) = inner.strip_prefix('/') {
            Tag::Close(rest.trim().to_string())
        } else if inner == "else" || inner == "^" {
            Tag::Else
        } else if inner.starts_with("else ") {
            return Err(format!("{{{{else …}}}} 체인은 지원하지 않습니다: {inner}"));
        } else if inner.starts_with(['>', '{', '&']) {
            return Err(format!("지원하지 않는 태그: {{{{{inner}}}}}"));
        } else {
            let (name, params, hash) = parse_call(inner)?;
            if params.is_empty() && hash.is_empty() {
                Tag::Mustache(parse_atom(&name)?)
            } else {
                Tag::Mustache(Expr::Sub(name, params))
            }
        };
        let is_block = !matches!(tag, Tag::Mustache(_));
        // 독립 줄 판정: 태그 앞은 줄 시작까지 공백, 뒤는 공백 + 개행(또는 끝).
        let line_start = src.get(..s).and_then(|h| h.rfind('\n')).map(|p| p + 1).unwrap_or(0);
        let before_ok = src.get(line_start..s).is_some_and(|b| b.chars().all(is_ws_inline));
        let mut after_len = 0usize;
        let mut after_ok = false;
        if is_block && before_ok {
            let tail = src.get(e..).unwrap_or("");
            let ws: usize = tail.chars().take_while(|c| is_ws_inline(*c)).map(char::len_utf8).sum();
            let rest = tail.get(ws..).unwrap_or("");
            if rest.is_empty() {
                after_ok = true;
                after_len = ws;
            } else if rest.starts_with('\n') {
                after_ok = true;
                after_len = ws + 1;
            } else if rest.starts_with("\r\n") {
                after_ok = true;
                after_len = ws + 2;
            }
        }
        let standalone = is_block && before_ok && after_ok;
        let text_end = if standalone { line_start.max(text_start) } else { s };
        if text_end > text_start {
            toks.push(Tok::Text(src.get(text_start..text_end).unwrap_or("").to_string()));
        }
        toks.push(Tok::Tag(tag));
        pos = e;
        text_start = if standalone { e + after_len } else { e };
    }
    if text_start < src.len() {
        toks.push(Tok::Text(src.get(text_start..).unwrap_or("").to_string()));
    }
    Ok(toks)
}

struct Frame {
    helper: String,
    params: Vec<Expr>,
    hash: Vec<(String, Expr)>,
    body: Vec<Node>,
    inverse: Vec<Node>,
    in_inverse: bool,
}

impl Template {
    /// 템플릿 문자열을 컴파일한다.
    pub fn compile(src: &str) -> Result<Self, String> {
        let toks = tokenize(src)?;
        let mut root: Vec<Node> = Vec::new();
        let mut stack: Vec<Frame> = Vec::new();
        fn current<'a>(root: &'a mut Vec<Node>, stack: &'a mut [Frame]) -> &'a mut Vec<Node> {
            match stack.last_mut() {
                Some(f) => {
                    if f.in_inverse {
                        &mut f.inverse
                    } else {
                        &mut f.body
                    }
                }
                None => root,
            }
        }
        for tok in toks {
            match tok {
                Tok::Text(t) => current(&mut root, &mut stack).push(Node::Text(t)),
                Tok::Tag(Tag::Comment) => {}
                Tok::Tag(Tag::Mustache(e)) => current(&mut root, &mut stack).push(Node::Mustache(e)),
                Tok::Tag(Tag::Open(helper, params, hash)) => {
                    stack.push(Frame { helper, params, hash, body: Vec::new(), inverse: Vec::new(), in_inverse: false });
                }
                Tok::Tag(Tag::Else) => match stack.last_mut() {
                    Some(f) if !f.in_inverse => f.in_inverse = true,
                    _ => return Err("짝이 없는 {{else}}".to_string()),
                },
                Tok::Tag(Tag::Close(name)) => {
                    let f = stack.pop().ok_or_else(|| format!("짝이 없는 {{{{/{name}}}}}"))?;
                    if f.helper != name {
                        return Err(format!("블록이 맞지 않습니다: {{{{#{}}}}} … {{{{/{name}}}}}", f.helper));
                    }
                    let node = Node::Block {
                        helper: f.helper,
                        params: f.params,
                        hash: f.hash,
                        body: f.body,
                        inverse: f.inverse,
                    };
                    current(&mut root, &mut stack).push(node);
                }
            }
        }
        if let Some(f) = stack.pop() {
            return Err(format!("닫히지 않은 블록: {{{{#{}}}}}", f.helper));
        }
        Ok(Self { nodes: root })
    }

    /// 컨텍스트로 렌더한 뒤 `format()`을 적용한다(원본 `prompt.render`).
    pub fn render(&self, ctx: &Value) -> Result<String, String> {
        let mut out = String::new();
        render_nodes(&self.nodes, ctx, None, &mut out)?;
        Ok(format(&out))
    }
}

/// 템플릿 문자열을 컴파일·렌더한다.
pub fn render(template: &str, ctx: &Value) -> Result<String, String> {
    Template::compile(template)?.render(ctx)
}

// ───────────────────────── 평가 ─────────────────────────

#[derive(Clone, Copy)]
struct Data {
    index: usize,
    len: usize,
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(_) => true,
    }
}

fn to_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 && !n.is_f64() => n.to_string(),
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(to_text).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

fn num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => 0.0,
    }
}

fn resolve_path<'v>(path: &str, this: &'v Value, data: Option<Data>) -> Cow<'v, Value> {
    if path == "this" || path == "." {
        return Cow::Borrowed(this);
    }
    if let Some(var) = path.strip_prefix('@') {
        return Cow::Owned(match (var, data) {
            ("index", Some(d)) => Value::from(d.index),
            ("first", Some(d)) => Value::Bool(d.index == 0),
            ("last", Some(d)) => Value::Bool(d.index + 1 == d.len),
            _ => Value::Null,
        });
    }
    let path = path.strip_prefix("this.").unwrap_or(path);
    let mut cur: &Value = this;
    for seg in path.split('.') {
        match cur {
            Value::Object(m) => match m.get(seg) {
                Some(v) => cur = v,
                None => return Cow::Owned(Value::Null),
            },
            Value::Array(a) => {
                if seg == "length" {
                    return Cow::Owned(Value::from(a.len()));
                }
                match seg.parse::<usize>().ok().and_then(|i| a.get(i)) {
                    Some(v) => cur = v,
                    None => return Cow::Owned(Value::Null),
                }
            }
            Value::String(s) => {
                if seg == "length" {
                    return Cow::Owned(Value::from(s.encode_utf16().count()));
                }
                return Cow::Owned(Value::Null);
            }
            _ => return Cow::Owned(Value::Null),
        }
    }
    Cow::Borrowed(cur)
}

fn eval<'v>(e: &Expr, this: &'v Value, data: Option<Data>) -> Result<Cow<'v, Value>, String> {
    Ok(match e {
        Expr::Path(p) => resolve_path(p, this, data),
        Expr::Str(s) => Cow::Owned(Value::String(s.clone())),
        Expr::Num(n) => Cow::Owned(serde_json::Number::from_f64(*n).map(Value::Number).unwrap_or(Value::Null)),
        Expr::Bool(b) => Cow::Owned(Value::Bool(*b)),
        Expr::Sub(name, args) => Cow::Owned(call_inline(name, args, this, data)?),
    })
}

static NULL: Value = Value::Null;

fn arg_at<'a>(vals: &'a [Cow<'_, Value>], i: usize) -> &'a Value {
    match vals.get(i) {
        Some(c) => c.as_ref(),
        None => &NULL,
    }
}

fn param<'v>(params: &[Expr], i: usize, this: &'v Value, data: Option<Data>) -> Result<Cow<'v, Value>, String> {
    match params.get(i) {
        Some(e) => eval(e, this, data),
        None => Ok(Cow::Owned(Value::Null)),
    }
}

fn contains(collection: &Value, item: &Value) -> bool {
    match collection {
        Value::Array(a) => a.iter().any(|x| x == item),
        Value::Object(m) => item.as_str().is_some_and(|k| m.contains_key(k)),
        _ => false,
    }
}

fn call_inline(name: &str, args: &[Expr], this: &Value, data: Option<Data>) -> Result<Value, String> {
    let vals = args.iter().map(|a| eval(a, this, data)).collect::<Result<Vec<_>, _>>()?;
    let arg = |i: usize| arg_at(&vals, i);
    Ok(match name {
        "includes" => Value::Bool(contains(arg(0), arg(1))),
        "not" => Value::Bool(!truthy(arg(0))),
        "join" => match arg(0) {
            Value::Array(a) => {
                let sep = arg(1).as_str().unwrap_or(", ");
                Value::String(a.iter().map(to_text).collect::<Vec<_>>().join(sep))
            }
            _ => Value::String(String::new()),
        },
        "default" => {
            if truthy(arg(0)) {
                arg(0).clone()
            } else {
                arg(1).clone()
            }
        }
        "len" => Value::from(match arg(0) {
            Value::Array(a) => a.len(),
            Value::String(s) => s.encode_utf16().count(),
            _ => 0,
        }),
        "add" => serde_json::Number::from_f64(num(arg(0)) + num(arg(1))).map(Value::Number).unwrap_or(Value::Null),
        "sub" => serde_json::Number::from_f64(num(arg(0)) - num(arg(1))).map(Value::Number).unwrap_or(Value::Null),
        "pluralize" => {
            let count = num(arg(0));
            let word = if count == 1.0 { arg(1) } else { arg(2) };
            Value::String(format!("{} {}", to_text(arg(0)), to_text(word)))
        }
        "escapeXml" => Value::String(
            to_text(arg(0)).replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;"),
        ),
        "jsonStringify" => Value::String(arg(0).to_string()),
        // `{{arg N}}`: 맥락 `args`의 N번째(1부터). 숫자가 아니거나 1보다 작으면 빈 글(원본 `registerHelper("arg")`).
        "arg" => {
            let index = match arg(0) {
                Value::Number(n) => n.as_f64().map(|f| f.trunc()),
                // JS `parseInt`: 앞 공백과 부호 뒤의 선행 숫자만 읽는다.
                Value::String(s) => {
                    let t = s.trim_start();
                    let (sign, digits) = match t.strip_prefix('-') {
                        Some(rest) => (-1.0, rest),
                        None => (1.0, t.strip_prefix('+').unwrap_or(t)),
                    };
                    let lead: String = digits.chars().take_while(char::is_ascii_digit).collect();
                    lead.parse::<f64>().ok().map(|v| sign * v)
                }
                _ => None,
            };
            let value = index.filter(|i| *i >= 1.0).and_then(|i| this.get("args").and_then(|a| a.get(i as usize - 1)));
            Value::String(value.map(to_text).unwrap_or_default())
        }
        other => return Err(format!("알 수 없는 헬퍼: {other}")),
    })
}

fn hash_str(hash: &[(String, Expr)], key: &str, this: &Value, data: Option<Data>) -> Result<Option<String>, String> {
    for (k, e) in hash {
        if k == key {
            let v = eval(e, this, data)?;
            return Ok(Some(to_text(v.as_ref())));
        }
    }
    Ok(None)
}

fn render_nodes(nodes: &[Node], this: &Value, data: Option<Data>, out: &mut String) -> Result<(), String> {
    for n in nodes {
        match n {
            Node::Text(t) => out.push_str(t),
            Node::Mustache(e) => {
                let v = eval(e, this, data)?;
                out.push_str(&to_text(v.as_ref()));
            }
            Node::Block { helper, params, hash, body, inverse } => {
                let first = |i: usize| param(params, i, this, data);
                match helper.as_str() {
                    "if" => {
                        let c = first(0)?;
                        let branch = if truthy(c.as_ref()) { body } else { inverse };
                        render_nodes(branch, this, data, out)?;
                    }
                    "unless" => {
                        let c = first(0)?;
                        let branch = if truthy(c.as_ref()) { inverse } else { body };
                        render_nodes(branch, this, data, out)?;
                    }
                    "ifAny" | "ifAll" => {
                        let mut results = Vec::with_capacity(params.len());
                        for e in params {
                            let v = eval(e, this, data)?;
                            results.push(truthy(v.as_ref()));
                        }
                        let ok = if helper.as_str() == "ifAny" { results.iter().any(|b| *b) } else { results.iter().all(|b| *b) };
                        render_nodes(if ok { body } else { inverse }, this, data, out)?;
                    }
                    "has" => {
                        let (a, b) = (first(0)?, first(1)?);
                        let found = contains(a.as_ref(), b.as_ref());
                        render_nodes(if found { body } else { inverse }, this, data, out)?;
                    }
                    "when" => {
                        let (l, r) = (first(0)?, first(2)?);
                        let opv = first(1)?;
                        let op = to_text(opv.as_ref());
                        let ok = match op.as_str() {
                            "==" | "===" => *l.as_ref() == *r.as_ref(),
                            "!=" | "!==" => *l.as_ref() != *r.as_ref(),
                            ">" => num(l.as_ref()) > num(r.as_ref()),
                            "<" => num(l.as_ref()) < num(r.as_ref()),
                            ">=" => num(l.as_ref()) >= num(r.as_ref()),
                            "<=" => num(l.as_ref()) <= num(r.as_ref()),
                            _ => false,
                        };
                        render_nodes(if ok { body } else { inverse }, this, data, out)?;
                    }
                    "each" => {
                        let coll = first(0)?;
                        match coll.as_ref() {
                            Value::Array(a) if !a.is_empty() => {
                                for (i, item) in a.iter().enumerate() {
                                    render_nodes(body, item, Some(Data { index: i, len: a.len() }), out)?;
                                }
                            }
                            Value::Object(m) if !m.is_empty() => {
                                for (i, item) in m.values().enumerate() {
                                    render_nodes(body, item, Some(Data { index: i, len: m.len() }), out)?;
                                }
                            }
                            _ => render_nodes(inverse, this, data, out)?,
                        }
                    }
                    "list" => {
                        let coll = first(0)?;
                        if let Value::Array(a) = coll.as_ref() {
                            let prefix = hash_str(hash, "prefix", this, data)?.unwrap_or_default();
                            let suffix = hash_str(hash, "suffix", this, data)?.unwrap_or_default();
                            let sep = hash_str(hash, "join", this, data)?
                                .unwrap_or_else(|| "\n".to_string())
                                .replace("\\n", "\n")
                                .replace("\\t", "\t");
                            for (i, item) in a.iter().enumerate() {
                                if i > 0 {
                                    out.push_str(&sep);
                                }
                                out.push_str(&prefix);
                                // 항목 본문은 형식 정리 전의 원문 그대로 이어 붙인다.
                                render_nodes(body, item, Some(Data { index: i, len: a.len() }), out)?;
                                out.push_str(&suffix);
                            }
                        }
                    }
                    other => return Err(format!("지원하지 않는 블록 헬퍼: {other}")),
                }
            }
        }
    }
    Ok(())
}

// ───────────────────────── format() ─────────────────────────

fn parse_fence(trimmed_start: &str) -> Option<(char, usize, &str)> {
    let c = trimmed_start.chars().next()?;
    if c != '`' && c != '~' {
        return None;
    }
    let run = trimmed_start.chars().take_while(|x| *x == c).count();
    if run < 3 {
        return None;
    }
    Some((c, run, trimmed_start.get(run..).unwrap_or("")))
}

fn is_closing_xml(s: &str) -> bool {
    let Some(inner) = s.strip_prefix("</").and_then(|r| r.strip_suffix('>')) else { return false };
    !inner.is_empty() && inner.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '-')
}

fn is_table_row(s: &str) -> bool {
    s.len() >= 2 && s.starts_with('|') && s.ends_with('|')
}

fn is_table_sep(s: &str) -> bool {
    if !(s.len() >= 3 && s.starts_with('|') && s.ends_with('|')) {
        return false;
    }
    let inner = s.get(1..s.len() - 1).unwrap_or("");
    !inner.is_empty() && inner.chars().all(|c| c == '-' || c == ':' || c == '|' || c.is_whitespace())
}

fn compact_table_row(line: &str) -> String {
    line.split('|').map(str::trim).collect::<Vec<_>>().join("|")
}

fn compact_table_sep(line: &str) -> String {
    let cells: Vec<String> = line
        .split('|')
        .filter(|c| !c.trim().is_empty())
        .map(|c| {
            let t = c.trim();
            match (t.starts_with(':'), t.ends_with(':')) {
                (true, true) => ":---:".to_string(),
                (true, false) => ":---".to_string(),
                (false, true) => "---:".to_string(),
                _ => "---".to_string(),
            }
        })
        .collect();
    format!("|{}|", cells.join("|"))
}

/// 원본 `prompt.format(content, { renderPhase: "post-render" })`.
/// 줄 끝 공백 제거, 연속 빈 줄 정리, 닫는 XML 태그 앞 빈 줄 제거, 표 압축. 코드 펜스 안은 건드리지 않는다.
pub fn format(content: &str) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    let mut result: Vec<String> = Vec::with_capacity(lines.len());
    let mut code_fence: Option<(char, usize)> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let raw = lines.get(i).copied().unwrap_or("");
        let mut line = raw.trim_end().to_string();
        let fence = parse_fence(line.trim_start()).map(|(c, n, rest)| (c, n, rest.to_string()));
        if let Some((marker, len)) = code_fence {
            if let Some((c, n, rest)) = &fence
                && *c == marker && *n >= len && rest.trim().is_empty() {
                    code_fence = None;
                }
            result.push(line);
            i += 1;
            continue;
        }
        if let Some((c, n, rest)) = &fence
            && (*c != '`' || !rest.contains('`')) {
                code_fence = Some((*c, *n));
                result.push(line);
                i += 1;
                continue;
            }
        let trimmed_start = line.trim_start().to_string();
        let trimmed = line.trim().to_string();
        if is_closing_xml(&trimmed_start) {
            // 아래에서 처리
        } else if is_table_sep(&trimmed_start) {
            let lead = line.len() - trimmed_start.len();
            line = format!("{}{}", line.get(..lead).unwrap_or(""), compact_table_sep(&trimmed_start));
        } else if is_table_row(&trimmed_start) {
            let lead = line.len() - trimmed_start.len();
            line = format!("{}{}", line.get(..lead).unwrap_or(""), compact_table_row(&trimmed_start));
        }
        if trimmed.is_empty() {
            let next_blank = lines.get(i + 1).map(|l| l.trim().is_empty()).unwrap_or(true);
            if next_blank {
                while result.last().is_some_and(|l| l.trim().is_empty()) {
                    result.pop();
                }
                while lines.get(i + 1).is_some_and(|l| l.trim().is_empty()) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            let prev_blank = result.last().map(|l| l.trim().is_empty()).unwrap_or(true);
            if prev_blank {
                i += 1;
                continue;
            }
        }
        if is_closing_xml(&trimmed) {
            while result.last().is_some_and(|l| l.trim().is_empty()) {
                result.pop();
            }
        }
        result.push(line);
        i += 1;
    }
    while result.last().is_some_and(|l| l.trim().is_empty()) {
        result.pop();
    }
    result.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 변수와_조건_블록() {
        let t = "A{{#if x}}[{{x}}]{{else}}(none){{/if}}B";
        assert_eq!(render(t, &json!({"x": "v"})).unwrap(), "A[v]B");
        assert_eq!(render(t, &json!({})).unwrap(), "A(none)B");
        assert_eq!(render(t, &json!({"x": []})).unwrap(), "A(none)B", "빈 배열은 거짓");
        assert_eq!(render("{{#unless s}}no{{/unless}}", &json!({"s": false})).unwrap(), "no");
    }

    #[test]
    fn 독립_줄_블록_태그는_줄째_사라진다() {
        let t = "a\n{{#if x}}\nb\n{{/if}}\nc\n";
        assert_eq!(render(t, &json!({"x": true})).unwrap(), "a\nb\nc");
        assert_eq!(render(t, &json!({"x": false})).unwrap(), "a\nc");
    }

    #[test]
    fn each와_list와_has() {
        let ctx = json!({"items": [{"n": "a"}, {"n": "b"}], "tools": ["read", "bash"], "files": ["x", "y"]});
        assert_eq!(render("{{#each items}}<{{n}}>{{/each}}", &ctx).unwrap(), "<a><b>");
        assert_eq!(render(r#"{{#list files prefix="- " join="\n"}}{{this}}{{/list}}"#, &ctx).unwrap(), "- x\n- y");
        assert_eq!(render(r#"{{#has tools "read"}}R{{else}}-{{/has}}{{#has tools "lsp"}}L{{else}}-{{/has}}"#, &ctx).unwrap(), "R-");
        assert_eq!(
            render(r#"{{#ifAny (includes tools "lsp") (includes tools "bash")}}yes{{/ifAny}}"#, &ctx).unwrap(),
            "yes"
        );
        assert_eq!(render("{{#each none}}x{{else}}empty{{/each}}", &ctx).unwrap(), "empty");
    }

    #[test]
    fn 점_경로와_length와_this() {
        let ctx = json!({"a": {"b": ["p", "q"]}, "r": {"x": "1"}});
        assert_eq!(render("{{a.b.length}}|{{r.x}}|{{#if a.b.length}}Y{{/if}}", &ctx).unwrap(), "2|1|Y");
        assert_eq!(render("{{#each a.b}}{{@index}}{{this}}{{/each}}", &ctx).unwrap(), "0p1q");
    }

    #[test]
    fn 렌더_후_format은_빈_줄을_줄이고_닫는_태그_앞_빈_줄을_없앤다() {
        let t = "<a>\nx\n\n\n\ny\n\n</a>\n\n";
        assert_eq!(render(t, &json!({})).unwrap(), "<a>\nx\ny\n</a>", "2줄 이상 연속 빈 줄은 통째로 제거");
        // 코드 펜스 안은 보존.
        let fenced = "```\na   \n\n\n\nb\n```";
        assert_eq!(format(fenced), "```\na\n\n\n\nb\n```");
    }

    #[test]
    fn 표는_압축된다() {
        assert_eq!(format("| a | b |\n| :--- | ---: |\n|  1  | 2 |"), "|a|b|\n|:---|---:|\n|1|2|");
    }

    #[test]
    fn 잘못된_템플릿은_오류() {
        assert!(render("{{#if x}}", &json!({})).unwrap_err().contains("닫히지 않은 블록"));
        assert!(render("{{/if}}", &json!({})).is_err());
        assert!(render("{{#table x}}{{/table}}", &json!({"x": [1]})).unwrap_err().contains("지원하지 않는"));
        assert!(render("{{x", &json!({})).unwrap_err().contains("닫히지 않은 태그"));
    }

    #[test]
    fn 이스케이프_없이_출력한다() {
        assert_eq!(render("{{v}}", &json!({"v": "<&>\""})).unwrap(), "<&>\"");
    }
}

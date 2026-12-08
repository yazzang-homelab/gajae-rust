//! 세션 HTML 내보내기. 원본 `export/html/index.ts`(`exportFromFile`·`exportSessionToHtml`)와 `template.macro.ts` 이식.
//!
//! 템플릿(`export/template.{html,css,js}`)·기본 테마(`export/{red-claw,blue-crab}.json`)는 원본 파일 그대로다.
//! 산출물은 템플릿 + 테마 변수 `<style>` + 세션 데이터(JSON을 base64로 인코딩)이며, 세션 데이터의 모든 문자열은
//! `export_redact`로 자격증명을 가린 뒤 직렬화한다.
//!
//! 차이(원본과 다른 점):
//! - 테마: `--export` 경로에서 원본은 설정을 읽기 전이라 항상 기본 자동 테마(`red-claw`, `COLORFGBG`가 밝은 배경이면 `blue-crab`)를
//!   쓴다. 호스트 경로의 `getCurrentThemeName()`은 `theme` 인자로 받는다. 사용자 정의 테마 파일은 읽지 않는다(내장 2종만).
//! - 원본은 세션 파일을 열 때 같은 이름의 아티팩트 디렉터리에 스필 잠금 흔적(`.session-memory.spill.*`)을 만든다. 만들지 않는다.
//! - 세션 파서는 `gjc_session::SessionManager`다. v1→v5 마이그레이션·콜드 스필 복원은 그쪽 미구현 범위를 따른다.

use crate::export_redact::{is_credential_key, redact_crash_secrets};
use base64::Engine;
use gjc_session::{Paths, SessionManager};
use regex::Regex;
use serde_json::{Map, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::LazyLock,
};

/// 원본 `APP_NAME`(출력 파일 기본 이름 접두사). 실행 파일 이름 `gjcn`이 아니라 원본 값이다.
const EXPORT_APP_NAME: &str = "gjc";
const TEMPLATE_HTML: &str = include_str!("../export/template.html");
const TEMPLATE_CSS: &str = include_str!("../export/template.css");
const TEMPLATE_JS: &str = include_str!("../export/template.js");
const THEME_RED_CLAW: &str = include_str!("../export/red-claw.json");
const THEME_BLUE_CRAB: &str = include_str!("../export/blue-crab.json");
const SESSION_MARKER: &str = "{{SESSION_DATA}}";
const REDACTED: &str = "«redacted»";

/// JS `\s` 집합(정규식 클래스 안쪽 내용).
const JS_WS: &str = "\\t\\n\\x0B\\x0C\\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

type Result<T> = std::result::Result<T, String>;

/// 호스트 경로가 넘기는 에이전트 상태(원본 `AgentState`의 내보내기에 쓰이는 부분).
#[derive(Debug, Clone, Default)]
pub struct ExportState {
    /// `state.systemPrompt.join("\n\n")`.
    pub system_prompt: Option<String>,
    /// `state.tools`의 `(name, description)`.
    pub tools: Option<Vec<(String, String)>>,
}

// ---------------------------------------------------------------------------
// 템플릿
// ---------------------------------------------------------------------------

fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
            || ('\u{2000}'..='\u{200a}').contains(&c)
    })
}

/// `template.macro.ts`의 CSS 축소: 주석 제거 → 공백 연속을 한 칸 → `{ } : ; ,` 주변 공백 제거 → trim.
fn minify_css(css: &str) -> String {
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/\*[\s\S]*?\*/").unwrap_or_else(|e| panic!("{e}")));
    static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("[{JS_WS}]+")).unwrap_or_else(|e| panic!("{e}")));
    static AROUND: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("[{JS_WS}]*([{{}}:;,])[{JS_WS}]*")).unwrap_or_else(|e| panic!("{e}")));
    let no_comments = COMMENT.replace_all(css, "");
    let one_space = WS.replace_all(&no_comments, " ");
    let tight = AROUND.replace_all(&one_space, "$1");
    js_trim(&tight).to_string()
}

/// `template.generated.ts`의 `TEMPLATE`: html의 `<template-css/>`·`<template-js/>`를 첫 한 곳씩 치환한다.
static TEMPLATE: LazyLock<String> = LazyLock::new(|| {
    TEMPLATE_HTML
        .replacen("<template-css/>", &format!("<style>{}</style>", minify_css(TEMPLATE_CSS)), 1)
        .replacen("<template-js/>", &format!("<script>{TEMPLATE_JS}</script>"), 1)
});

// ---------------------------------------------------------------------------
// 테마 색
// ---------------------------------------------------------------------------

/// `theme.ts`의 `ansi256ToHex`.
fn ansi256_to_hex(index: i64) -> String {
    const BASIC: [&str; 16] = [
        "#000000", "#800000", "#008000", "#808000", "#000080", "#800080", "#008080", "#c0c0c0", "#808080", "#ff0000", "#00ff00",
        "#ffff00", "#0000ff", "#ff00ff", "#00ffff", "#ffffff",
    ];
    if index < 16 {
        return BASIC.get(index.max(0) as usize).copied().unwrap_or("#000000").to_string();
    }
    if index < 232 {
        let cube = index - 16;
        let hex = |n: i64| if n == 0 { 0 } else { 55 + n * 40 };
        return format!("#{:02x}{:02x}{:02x}", hex(cube / 36), hex((cube % 36) / 6), hex(cube % 6));
    }
    let gray = 8 + (index - 232) * 10;
    format!("#{gray:02x}{gray:02x}{gray:02x}")
}

/// 색 값: 문자열 또는 ANSI 256 번호.
#[derive(Clone, Debug)]
enum Color {
    Text(String),
    Num(i64),
}

fn color_of(v: &Value) -> Option<Color> {
    match v {
        Value::String(s) => Some(Color::Text(s.clone())),
        Value::Number(n) => n.as_i64().map(Color::Num),
        _ => None,
    }
}

/// `resolveVarRefs`.
fn resolve_var_refs(value: &Color, vars: &Map<String, Value>, visited: &mut Vec<String>) -> Result<Color> {
    let name = match value {
        Color::Num(_) => return Ok(value.clone()),
        Color::Text(s) if s.is_empty() || s.starts_with('#') => return Ok(value.clone()),
        Color::Text(s) => s,
    };
    if visited.contains(name) {
        return Err(format!("Circular variable reference detected: {name}"));
    }
    let Some(next) = vars.get(name).and_then(color_of) else {
        return Err(format!("Variable reference not found: {name}"));
    };
    visited.push(name.clone());
    resolve_var_refs(&next, vars, visited)
}

fn load_theme(name: &str) -> Result<Value> {
    let src = match name {
        "red-claw" => THEME_RED_CLAW,
        "blue-crab" => THEME_BLUE_CRAB,
        other => return Err(format!("Theme not found: {other}")),
    };
    serde_json::from_str(src).map_err(|e| format!("Failed to parse theme {name}: {e}"))
}

/// 원본 `getDefaultTheme()`(설정을 읽기 전): `COLORFGBG`의 배경 번호가 8 이상이면 밝은 테마.
fn default_theme_name() -> &'static str {
    if let Ok(v) = std::env::var("COLORFGBG")
        && !v.is_empty()
    {
        let parts: Vec<&str> = v.split(';').collect();
        if parts.len() >= 2
            && let Some(bg) = parse_int_prefix(parts[1])
        {
            return if bg < 8 { "red-claw" } else { "blue-crab" };
        }
    }
    "red-claw"
}

/// JS `parseInt(s, 10)`: 앞 공백 뒤의 부호·숫자 접두를 읽는다. 숫자가 없으면 `None`.
fn parse_int_prefix(s: &str) -> Option<i64> {
    let t = js_trim(s);
    let (neg, digits) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let n: i64 = digits.get(..end)?.parse().ok()?;
    Some(if neg { -n } else { n })
}

fn css_color_or_fallback(value: Option<&str>, fallback: &str) -> String {
    static SAFE: LazyLock<Regex> = LazyLock::new(|| {
        let ws = format!("[{JS_WS}]*");
        Regex::new(&format!(
            r"^(?:#[0-9a-fA-F]{{3,8}}|rgb\({ws}[0-9]{{1,3}}{ws},{ws}[0-9]{{1,3}}{ws},{ws}[0-9]{{1,3}}{ws}\)|rgba\({ws}[0-9]{{1,3}}{ws},{ws}[0-9]{{1,3}}{ws},{ws}[0-9]{{1,3}}{ws},{ws}(?:0|1|0?\.[0-9]+){ws}\))$"
        ))
        .unwrap_or_else(|e| panic!("{e}"))
    });
    match value.map(js_trim) {
        Some(t) if !t.is_empty() && SAFE.is_match(t) => t.to_string(),
        _ => fallback.to_string(),
    }
}

fn parse_color(color: &str) -> Option<(i64, i64, i64)> {
    static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#([0-9a-fA-F]{2})([0-9a-fA-F]{2})([0-9a-fA-F]{2})$").unwrap_or_else(|e| panic!("{e}")));
    static RGB: LazyLock<Regex> = LazyLock::new(|| {
        let ws = format!("[{JS_WS}]*");
        Regex::new(&format!(r"^rgb{ws}\({ws}([0-9]+){ws},{ws}([0-9]+){ws},{ws}([0-9]+){ws}\)$")).unwrap_or_else(|e| panic!("{e}"))
    });
    if let Some(c) = HEX.captures(color) {
        let h = |i: usize| i64::from_str_radix(&c[i], 16).unwrap_or(0);
        return Some((h(1), h(2), h(3)));
    }
    let c = RGB.captures(color)?;
    let n = |i: usize| c[i].parse::<i64>().unwrap_or(i64::MAX);
    Some((n(1), n(2), n(3)))
}

fn luminance(r: i64, g: i64, b: i64) -> f64 {
    let lin = |c: i64| {
        let s = c as f64 / 255.0;
        if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

/// JS `Math.round`(양수): 0.5는 올림.
fn js_round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

fn adjust_brightness(color: &str, factor: f64) -> String {
    let Some((r, g, b)) = parse_color(color) else { return color.to_string() };
    let adj = |c: i64| js_round(c as f64 * factor).clamp(0.0, 255.0) as i64;
    format!("rgb({}, {}, {})", adj(r), adj(g), adj(b))
}

/// `(pageBg, cardBg, infoBg)`.
fn derive_export_colors(base: &str) -> (String, String, String) {
    let Some((r, g, b)) = parse_color(base) else {
        return ("rgb(24, 24, 30)".into(), "rgb(30, 30, 36)".into(), "rgb(60, 55, 40)".into());
    };
    if luminance(r, g, b) > 0.5 {
        (
            adjust_brightness(base, 0.96),
            base.to_string(),
            format!("rgb({}, {}, {})", (r + 10).min(255), (g + 5).min(255), (b - 20).max(0)),
        )
    } else {
        (
            adjust_brightness(base, 0.7),
            adjust_brightness(base, 0.85),
            format!("rgb({}, {}, {})", (r + 20).min(255), (g + 15).min(255), b),
        )
    }
}

/// `generateThemeVars`: `:root` 안에 들어갈 CSS 변수 목록.
fn generate_theme_vars(theme_name: Option<&str>) -> Result<String> {
    let name = match theme_name {
        Some(n) => n,
        None => default_theme_name(),
    };
    let theme = load_theme(name)?;
    let empty = Map::new();
    let vars = theme.get("vars").and_then(Value::as_object).unwrap_or(&empty);
    let colors_json = theme.get("colors").and_then(Value::as_object).unwrap_or(&empty);

    // 밝은 테마 판정(`isThemeJsonLight`): userMessageBg가 `#rrggbb`이고 휘도 > 0.5.
    let is_light = (|| {
        let c = colors_json.get("userMessageBg").and_then(color_of)?;
        let Color::Text(t) = resolve_var_refs(&c, vars, &mut Vec::new()).ok()? else { return None };
        if !t.starts_with('#') || t.len() != 7 {
            return None;
        }
        let ch = |i: usize| i64::from_str_radix(&t[i..i + 2], 16).ok().map(|v| v as f64 / 255.0);
        Some(0.2126 * ch(1)? + 0.7152 * ch(3)? + 0.0722 * ch(5)? > 0.5)
    })()
    .unwrap_or(false);
    let default_text = if is_light { "#000000" } else { "#e5e5e7" };

    let mut css: Vec<(String, String)> = Vec::with_capacity(colors_json.len());
    for (key, value) in colors_json {
        let Some(c) = color_of(value) else { continue };
        let resolved = resolve_var_refs(&c, vars, &mut Vec::new())?;
        let text = match resolved {
            Color::Num(n) => ansi256_to_hex(n),
            Color::Text(s) if s.is_empty() => default_text.to_string(),
            Color::Text(s) => s,
        };
        css.push((key.clone(), text));
    }
    let mut lines: Vec<String> = css.iter().map(|(k, v)| format!("--{k}: {};", css_color_or_fallback(Some(v), "transparent"))).collect();

    let export = theme_export_colors(&theme, vars);
    let user_bg = css.iter().find(|(k, _)| k == "userMessageBg").map(|(_, v)| v.as_str()).filter(|v| !v.is_empty()).unwrap_or("#343541");
    let (page, card, info) = derive_export_colors(user_bg);
    lines.push(format!("--body-bg: {};", css_color_or_fallback(export.0.as_deref(), &page)));
    lines.push(format!("--container-bg: {};", css_color_or_fallback(export.1.as_deref(), &card)));
    lines.push(format!("--info-bg: {};", css_color_or_fallback(export.2.as_deref(), &info)));
    Ok(lines.join(" "))
}

/// `getThemeExportColors`: 오류가 나면 전부 없음.
fn theme_export_colors(theme: &Value, vars: &Map<String, Value>) -> (Option<String>, Option<String>, Option<String>) {
    let Some(section) = theme.get("export").and_then(Value::as_object) else { return (None, None, None) };
    let resolve = |key: &str| -> Result<Option<String>> {
        let Some(v) = section.get(key).and_then(color_of) else { return Ok(None) };
        Ok(Some(match v {
            Color::Num(n) => ansi256_to_hex(n),
            Color::Text(s) if s.is_empty() || s.starts_with('#') => s,
            Color::Text(s) => {
                let var_name = s.strip_prefix('$').unwrap_or(&s).to_string();
                if vars.contains_key(&var_name) {
                    match resolve_var_refs(&Color::Text(var_name), vars, &mut Vec::new())? {
                        Color::Num(n) => ansi256_to_hex(n),
                        Color::Text(t) => t,
                    }
                } else {
                    s
                }
            }
        }))
    };
    match (resolve("pageBg"), resolve("cardBg"), resolve("infoBg")) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => (None, None, None),
    }
}

// ---------------------------------------------------------------------------
// 세션 데이터 직렬화(JSON.stringify 호환) + 가림
// ---------------------------------------------------------------------------

/// JS 배열 인덱스 키(`"0"`, `"12"`, … 2^32-2 이하)인가.
fn array_index(key: &str) -> Option<u64> {
    if key.is_empty() || key.len() > 10 || (key.len() > 1 && key.starts_with('0')) || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u64>().ok().filter(|n| *n <= 4_294_967_294)
}

/// JS 객체의 키 순회 순서: 인덱스 키 오름차순, 그다음 삽입 순서.
fn ordered_keys(map: &Map<String, Value>) -> Vec<&String> {
    let mut idx: Vec<(u64, &String)> = map.keys().filter_map(|k| array_index(k).map(|n| (n, k))).collect();
    idx.sort_by_key(|(n, _)| *n);
    idx.into_iter().map(|(_, k)| k).chain(map.keys().filter(|k| array_index(k).is_none())).collect()
}

/// JS `Number.prototype.toString`.
fn js_number(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if !v.is_finite() {
        return "null".into();
    }
    let neg = v < 0.0;
    // `{:e}`는 최단 왕복 표현의 `d.ddde±x`.
    let sci = format!("{:e}", v.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e < 0 { '-' } else { '+' };
        if k == 1 { format!("{digits}e{sign}{}", e.abs()) } else { format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs()) }
    };
    if neg { format!("-{body}") } else { body }
}

/// `JSON.stringify(JSON.parse(...))`와 같은 직렬화(키 순서·숫자 표기).
fn emit_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&js_number(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                emit_json(item, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, k) in ordered_keys(m).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                if let Some(item) = m.get(k) {
                    emit_json(item, out);
                }
            }
            out.push('}');
        }
    }
}

fn redacted_value() -> Value {
    Value::String(REDACTED.into())
}

/// `redactJsonValue`.
fn redact_json_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_crash_secrets(s)),
        Value::Array(a) => {
            let flat_kv = !a.is_empty() && a.len() % 2 == 0 && a.iter().enumerate().all(|(i, item)| i % 2 == 1 || item.is_string());
            if flat_kv {
                return Value::Array(
                    a.iter()
                        .enumerate()
                        .map(|(i, item)| {
                            if i % 2 == 1
                                && let Some(key) = a[i - 1].as_str()
                                && is_credential_key(key)
                            {
                                return redacted_value();
                            }
                            redact_json_value(item)
                        })
                        .collect(),
                );
            }
            Value::Array(a.iter().map(redact_json_value).collect())
        }
        Value::Object(source) => {
            let keys = ordered_keys(source);
            let mut has_credential_header_name = false;
            let mut has_header_value = false;
            for key in &keys {
                let field = key.to_lowercase();
                if field == "value" || field == "values" {
                    has_header_value = true;
                }
                if field != "name" && field != "key" {
                    continue;
                }
                if let Some(Value::String(name)) = source.get(*key)
                    && is_credential_key(name)
                {
                    has_credential_header_name = true;
                }
            }
            let redact_header_value = has_credential_header_name && has_header_value;
            let mut redacted = Map::new();
            let mut next_suffix: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
            for key in keys {
                let redacted_key = unique_key(&redacted, redact_crash_secrets(key), &mut next_suffix);
                let field = key.to_lowercase();
                let item = &source[key];
                let new_value = if redact_header_value && (field == "value" || field == "values") {
                    match item {
                        Value::Array(a) if field == "values" => Value::Array(a.iter().map(|_| redacted_value()).collect()),
                        _ => redacted_value(),
                    }
                } else if is_credential_key(key) {
                    redacted_value()
                } else if let Value::String(s) = item {
                    Value::String(redact_crash_secrets(s))
                } else {
                    redact_json_value(item)
                };
                redacted.insert(redacted_key, new_value);
            }
            Value::Object(redacted)
        }
        other => other.clone(),
    }
}

/// `uniqueJsonObjectKey`: 가림 뒤 키가 겹치면 `#2`, `#3`… 을 붙인다.
fn unique_key(target: &Map<String, Value>, key: String, next: &mut std::collections::HashMap<String, u64>) -> String {
    if !target.contains_key(&key) {
        return key;
    }
    let mut suffix = next.get(&key).copied().unwrap_or(2);
    let mut candidate = format!("{key}#{suffix}");
    while target.contains_key(&candidate) {
        suffix += 1;
        candidate = format!("{key}#{suffix}");
    }
    next.insert(key, suffix + 1);
    candidate
}

/// `sessionEmbedJson`.
fn session_embed_json(value: &Value) -> String {
    let mut out = String::new();
    emit_json(&redact_json_value(value), &mut out);
    out
}

// ---------------------------------------------------------------------------
// 경로·파일
// ---------------------------------------------------------------------------

/// libuv 오류 이름·설명(노드 `fs` 오류 문구용).
fn errno_name(errno: i32) -> Option<(&'static str, &'static str)> {
    Some(match errno {
        libc::ENOENT => ("ENOENT", "no such file or directory"),
        libc::EISDIR => ("EISDIR", "illegal operation on a directory"),
        libc::EACCES => ("EACCES", "permission denied"),
        libc::ELOOP => ("ELOOP", "too many symbolic links encountered"),
        libc::ENOTDIR => ("ENOTDIR", "not a directory"),
        libc::EROFS => ("EROFS", "read-only file system"),
        libc::ENOSPC => ("ENOSPC", "no space left on device"),
        libc::EEXIST => ("EEXIST", "file already exists"),
        libc::EPERM => ("EPERM", "operation not permitted"),
        libc::ENAMETOOLONG => ("ENAMETOOLONG", "name too long"),
        libc::EMFILE => ("EMFILE", "too many open files"),
        libc::ENXIO => ("ENXIO", "no such device or address"),
        libc::EBUSY => ("EBUSY", "resource busy or locked"),
        libc::EIO => ("EIO", "i/o error"),
        _ => return None,
    })
}

/// 노드 `fs`의 `CODE: description, syscall 'path'` 형식.
fn fs_error(e: &std::io::Error, syscall: &str, path: &str) -> String {
    match e.raw_os_error().and_then(errno_name) {
        Some((code, desc)) => format!("{code}: {desc}, {syscall} '{path}'"),
        None => e.to_string(),
    }
}

fn is_enoent(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// `canonicalizeExportPath`: 존재하는 가장 깊은 조상을 realpath로 풀고 나머지를 이어 붙인다(심볼릭 링크 따라감).
fn canonicalize_export_path(target: &Path, symlinks: &mut Vec<PathBuf>) -> Result<PathBuf> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let resolved = normalize(&cwd.join(target));
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match fs::canonicalize(&current) {
            Ok(real) => {
                let mut p = real;
                for part in tail.iter().rev() {
                    p.push(part);
                }
                return Ok(p);
            }
            Err(e) if is_enoent(&e) => {}
            Err(e) => return Err(fs_error(&e, "realpath", &current.to_string_lossy())),
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if symlinks.contains(&current) {
                    return Err("HTML export path contains a symlink loop".into());
                }
                let link = fs::read_link(&current).map_err(|e| fs_error(&e, "readlink", &current.to_string_lossy()))?;
                let mut next = current.parent().unwrap_or(Path::new("/")).join(link);
                for part in tail.iter() {
                    next.push(part);
                }
                symlinks.push(current.clone());
                return canonicalize_export_path(&next, symlinks);
            }
            Ok(_) => {}
            Err(e) if is_enoent(&e) => {}
            Err(e) => return Err(fs_error(&e, "lstat", &current.to_string_lossy())),
        }
        let Some(parent) = current.parent().map(Path::to_path_buf) else { return Ok(resolved) };
        let Some(base) = current.file_name().map(std::ffi::OsString::from) else { return Ok(resolved) };
        tail.push(base);
        current = parent;
    }
}

/// `path.resolve`처럼 `.`·`..`을 어휘적으로 정리한다.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn stat_identity(p: &Path) -> Result<Option<(u64, u64)>> {
    match fs::metadata(p) {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(e) if is_enoent(&e) => Ok(None),
        Err(e) => Err(fs_error(&e, "stat", &p.to_string_lossy())),
    }
}

const ALIAS_ERROR: &str = "HTML export output must not overwrite the source transcript";

/// `assertExportDoesNotAliasSource`.
fn assert_export_does_not_alias_source(source: &Path, output: &Path) -> Result<()> {
    let a = canonicalize_export_path(source, &mut Vec::new())?;
    let b = canonicalize_export_path(output, &mut Vec::new())?;
    if a == b {
        return Err(ALIAS_ERROR.into());
    }
    if let (Some(x), Some(y)) = (stat_identity(source)?, stat_identity(output)?)
        && x == y
    {
        return Err(ALIAS_ERROR.into());
    }
    Ok(())
}

/// `openHtmlExportDestination`: `O_WRONLY|O_CREAT|O_NOFOLLOW`, 모드 0600, 열린 기술자에 chmod 0600.
fn open_destination(output: &str) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(output)
        .map_err(|e| fs_error(&e, "open", output))?;
    file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|e| fs_error(&e, "fchmod", output))?;
    Ok(file)
}

/// `openHtmlExportDescriptors`: 소스(`O_RDONLY|O_NONBLOCK|O_NOFOLLOW`, 없으면 무시)와 대상을 열고 같은 파일이면 거부한 뒤 대상을 비운다.
fn open_descriptors(source: &str, output: &str) -> Result<File> {
    let source_file = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(source) {
        Ok(f) => Some(f),
        Err(e) if is_enoent(&e) => None,
        Err(e) => return Err(fs_error(&e, "open", source)),
    };
    assert_export_does_not_alias_source(Path::new(source), Path::new(output))?;
    let dest = open_destination(output)?;
    if let Some(src) = &source_file {
        let s = src.metadata().map_err(|e| e.to_string())?;
        let d = dest.metadata().map_err(|e| e.to_string())?;
        if (s.dev(), s.ino()) == (d.dev(), d.ino()) {
            return Err(ALIAS_ERROR.into());
        }
    }
    dest.set_len(0).map_err(|e| fs_error(&e, "ftruncate", output))?;
    Ok(dest)
}

/// Owner-only sibling temp file for atomic HTML export (`createHtmlExportTempFile`).
fn create_html_export_temp_file(output: &str) -> Result<(PathBuf, File)> {
    let out_path = Path::new(output);
    let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let base = out_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "export".to_string());
    let temp_path = parent.join(format!(".{base}.{}.tmp", uuid::Uuid::new_v4()));
    let temp_str = temp_path.to_string_lossy().into_owned();
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&temp_path)
        .map_err(|e| fs_error(&e, "open", &temp_str))?;
    if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
        drop(file);
        remove_html_export_temp_file(&temp_path);
        return Err(fs_error(&e, "fchmod", &temp_str));
    }
    Ok((temp_path, file))
}

/// Opens an existing output read-only to verify it does not alias the source (`openExistingHtmlExportOutput`).
fn open_existing_html_export_output(output: &str) -> Result<Option<File>> {
    match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(output) {
        Ok(f) => Ok(Some(f)),
        Err(e) if is_enoent(&e) || e.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        Err(e) => Err(fs_error(&e, "open", output)),
    }
}

/// Removes an unfinished HTML export temp file; a missing file is ignored (`removeHtmlExportTempFile`).
fn remove_html_export_temp_file(temp_path: &Path) {
    let _ = fs::remove_file(temp_path);
}

/// A regular file or nothing yet: renaming a sibling temp file over it replaces it atomically (`isRegularOrMissingOutput`).
fn is_regular_or_missing_output(output: &str) -> Result<bool> {
    match fs::symlink_metadata(output) {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if is_enoent(&e) => Ok(true),
        Err(e) => Err(fs_error(&e, "lstat", output)),
    }
}

/// Like `open_descriptors`, but opens a sibling temp file to write instead of the output,
/// comparing the existing output's `(dev, ino)` against source without writing to output (`openAtomicHtmlExportDescriptors`).
fn open_atomic_descriptors(source: &str, output: &str) -> Result<(Option<File>, PathBuf, File)> {
    let source_file = if source.is_empty() {
        None
    } else {
        match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(source) {
            Ok(f) => Some(f),
            Err(e) if is_enoent(&e) => None,
            Err(e) => return Err(fs_error(&e, "open", source)),
        }
    };
    if !source.is_empty() {
        assert_export_does_not_alias_source(Path::new(source), Path::new(output))?;
    }
    if let Some(existing) = open_existing_html_export_output(output)?
        && let Some(src) = &source_file
    {
        let s = src.metadata().map_err(|e| e.to_string())?;
        let d = existing.metadata().map_err(|e| e.to_string())?;
        if (s.dev(), s.ino()) == (d.dev(), d.ino()) {
            return Err(ALIAS_ERROR.into());
        }
    }
    let (temp_path, temp_file) = create_html_export_temp_file(output)?;
    Ok((source_file, temp_path, temp_file))
}

/// Streaming standard Base64 encoder that writes 3-byte-aligned chunks straight to a sink
/// so large bounded snapshots never materialize the full HTML document in memory.
struct Base64StreamWriter<W: Write> {
    out: W,
    rem: [u8; 2],
    rem_len: usize,
    buf: String,
}

impl<W: Write> Base64StreamWriter<W> {
    fn new(out: W) -> Self {
        Self { out, rem: [0; 2], rem_len: 0, buf: String::new() }
    }

    fn write_bytes(&mut self, mut input: &[u8]) -> io::Result<()> {
        if input.is_empty() {
            return Ok(());
        }
        if self.rem_len > 0 {
            let need = 3 - self.rem_len;
            if input.len() < need {
                self.rem[self.rem_len..self.rem_len + input.len()].copy_from_slice(input);
                self.rem_len += input.len();
                return Ok(());
            }
            let mut block = [0u8; 3];
            block[..self.rem_len].copy_from_slice(&self.rem[..self.rem_len]);
            block[self.rem_len..].copy_from_slice(&input[..need]);
            self.rem_len = 0;
            input = &input[need..];
            self.buf.clear();
            base64::engine::general_purpose::STANDARD.encode_string(block, &mut self.buf);
            self.out.write_all(self.buf.as_bytes())?;
        }
        let full = (input.len() / 3) * 3;
        if full > 0 {
            // Process in bounded 24 KiB chunks to keep peak scratch buffer small.
            for chunk in input[..full].chunks(24 * 1024) {
                self.buf.clear();
                base64::engine::general_purpose::STANDARD.encode_string(chunk, &mut self.buf);
                self.out.write_all(self.buf.as_bytes())?;
            }
        }
        let tail = &input[full..];
        if !tail.is_empty() {
            self.rem[..tail.len()].copy_from_slice(tail);
            self.rem_len = tail.len();
        }
        Ok(())
    }

    fn write_str(&mut self, s: &str) -> io::Result<()> {
        self.write_bytes(s.as_bytes())
    }

    fn finish(mut self) -> io::Result<W> {
        if self.rem_len > 0 {
            self.buf.clear();
            base64::engine::general_purpose::STANDARD.encode_string(&self.rem[..self.rem_len], &mut self.buf);
            self.out.write_all(self.buf.as_bytes())?;
            self.rem_len = 0;
        }
        Ok(self.out)
    }
}

// ---------------------------------------------------------------------------
// 생성기
// ---------------------------------------------------------------------------

/// 템플릿 + 테마 변수 + base64 세션 데이터로 완성된 HTML을 만든다(`writeSessionHtml`의 본문).
#[cfg(test)]
pub fn render_html(header: &Value, entries: &[Value], leaf_id: Option<&str>, state: Option<&ExportState>, theme_name: Option<&str>) -> Result<String> {
    let theme_vars = generate_theme_vars(theme_name)?;
    let themed = TEMPLATE.replacen("<theme-vars/>", &format!("<style>:root {{ {theme_vars} }}</style>"), 1);
    let marker = themed.find(SESSION_MARKER).ok_or("HTML export template is missing the session-data marker")?;

    let mut data = format!("{{\"header\":{},\"entries\":[", session_embed_json(header));
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            data.push(',');
        }
        data.push_str(&session_embed_json(entry));
    }
    let leaf = leaf_id.map_or(Value::Null, |s| Value::String(s.into()));
    data.push_str(&format!("],\"leafId\":{}", session_embed_json(&leaf)));
    if let Some(state) = state {
        if let Some(prompt) = &state.system_prompt {
            data.push_str(&format!(",\"systemPrompt\":{}", session_embed_json(&Value::String(prompt.clone()))));
        }
        if let Some(tools) = &state.tools {
            let list: Vec<Value> = tools
                .iter()
                .map(|(name, description)| {
                    let mut m = Map::new();
                    m.insert("name".into(), Value::String(name.clone()));
                    m.insert("description".into(), Value::String(description.clone()));
                    Value::Object(m)
                })
                .collect();
            data.push_str(&format!(",\"tools\":{}", session_embed_json(&Value::Array(list))));
        }
    }
    data.push('}');

    let encoded = base64::engine::general_purpose::STANDARD.encode(data.as_bytes());
    let mut html = String::with_capacity(themed.len() + encoded.len());
    html.push_str(&themed[..marker]);
    html.push_str(&encoded);
    html.push_str(&themed[marker + SESSION_MARKER.len()..]);
    Ok(html)
}

/// 원본이 세션 엔트리를 내보내기 데이터로 만드는 변환(`visitEntriesForExport`):
/// 1. 읽을 때(`sanitizeLoadedSessionEntryReplayMetadata`→`sanitizeRehydratedOpenAIResponsesAssistantMessage`)
///    `providerPayload.type == "openaiResponsesHistory"`인 assistant 메시지에서 `providerPayload`와 thinking 블록의
///    `thinkingSignature`를 지운다.
/// 2. 영속된 `blob:sha256:` 참조(이미지 `data`·`image_url`)를 블롭 저장소(`blobs`)의 내용으로 되살린다.
///    블롭이 없으면 `[Session resident <kind> blob missing: sha256:<해시>; original content unavailable]`.
/// 3. 압축으로 밀려난 내용(`evictedContent`의 콜드 스필 참조)을 블롭에서 되살린다(`rehydrateColdSpillEntry`).
fn loaded_entry(raw: &Value, blobs: &Path) -> Value {
    let mut entry = raw.clone();
    sanitize_replay_metadata(&mut entry);
    resolve_blob_refs(&mut entry, None, blobs);
    rehydrate_cold_spill_entry(&mut entry, blobs);
    strip_undefined(&mut entry);
    entry
}

/// JS의 `undefined` 값. 원본은 `{ ...block, thinkingSignature: undefined }`처럼 키를 남겨 두므로, 콜드 스필 복원이
/// 그 자리를 다시 채울 수 있다. 복원이 끝난 뒤 `JSON.stringify`처럼 이 값을 가진 키를 버린다.
const UNDEFINED: &str = "\u{1}gjc-undefined\u{1}";

fn strip_undefined(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(strip_undefined),
        Value::Object(map) => {
            map.retain(|_, v| !matches!(v, Value::String(s) if s == UNDEFINED));
            map.values_mut().for_each(strip_undefined);
        }
        _ => {}
    }
}

fn sanitize_replay_metadata(entry: &mut Value) {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return;
    }
    let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut) else { return };
    if message.get("role").and_then(Value::as_str) != Some("assistant")
        || message.get("providerPayload").and_then(|p| p.get("type")).and_then(Value::as_str) != Some("openaiResponsesHistory")
    {
        return;
    }
    if let Some(Value::Array(content)) = message.get_mut("content") {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("thinking")
                && let Some(obj) = block.as_object_mut()
                && obj.contains_key("thinkingSignature")
            {
                obj.insert("thinkingSignature".into(), Value::String(UNDEFINED.into()));
            }
        }
    }
    message.insert("providerPayload".into(), Value::String(UNDEFINED.into()));
}

/// `parseBlobRef`: `blob:sha256:` + 소문자 16진 64자.
fn parse_blob_ref(data: &str) -> Option<&str> {
    let hash = data.strip_prefix("blob:sha256:")?;
    (hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(hash)
}

/// 영속 참조를 되살린 값. `image_data`면 base64, 아니면 UTF-8 텍스트(데이터 URL).
fn materialize_blob(reference: &str, image_data: bool, blobs: &Path) -> String {
    let Some(hash) = parse_blob_ref(reference) else { return reference.to_string() };
    match fs::read(blobs.join(hash)) {
        Ok(bytes) if image_data => base64::engine::general_purpose::STANDARD.encode(bytes),
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => format!(
            "[Session resident {} blob missing: sha256:{hash}; original content unavailable]",
            if image_data { "imageData" } else { "imageUrl" }
        ),
    }
}

/// `residentizePersistedBlobRefs` + 읽기 시점 구체화를 한 번에 한다. `key`는 이 값이 놓인 부모 키.
fn resolve_blob_refs(value: &mut Value, key: Option<&str>, blobs: &Path) {
    match value {
        Value::Array(items) => {
            for item in items {
                resolve_blob_refs(item, key, blobs);
            }
        }
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image")
                && let Some(Value::String(data)) = map.get("data")
                && parse_blob_ref(data).is_some()
            {
                let resolved = materialize_blob(data, true, blobs);
                map.insert("data".into(), Value::String(resolved));
            }
            if let Some(image_url) = map.get_mut("image_url") {
                match image_url {
                    Value::String(url) if parse_blob_ref(url).is_some() => *url = materialize_blob(url, false, blobs),
                    Value::Object(inner) => {
                        if let Some(Value::String(url)) = inner.get("url")
                            && parse_blob_ref(url).is_some()
                        {
                            let resolved = materialize_blob(url, false, blobs);
                            inner.insert("url".into(), Value::String(resolved));
                        }
                    }
                    _ => {}
                }
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                let Some(child) = map.get_mut(&k) else { continue };
                if k == "data"
                    && key != Some("content")
                    && let Value::String(text) = child
                    && parse_blob_ref(text).is_some()
                {
                    *text = materialize_blob(text, false, blobs);
                    continue;
                }
                resolve_blob_refs(child, Some(&k), blobs);
            }
        }
        _ => {}
    }
}

const COLD_SPILL_ARGUMENTS_SENTINEL_KEY: &str = "__gjcColdSpillArguments";

/// 콜드 스필 경로 잇기. v1은 세그먼트 안의 `\`·`.`을 이스케이프하고, 그 이전 표기는 날 것으로 `.`으로 잇는다.
fn cold_join(base: &str, segment: &str, v1: bool) -> String {
    if !v1 {
        return format!("{base}.{segment}");
    }
    let mut escaped = String::with_capacity(segment.len());
    for c in segment.chars() {
        if c == '\\' || c == '.' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    format!("{base}.{escaped}")
}

fn cold_unavailable(reference: &Map<String, Value>) -> String {
    let r = reference.get("ref").and_then(Value::as_str).unwrap_or("");
    let chars = reference.get("originalChars").and_then(Value::as_f64).map_or_else(|| "NaN".to_string(), js_number);
    format!("[Cold-spill blob unavailable: {r}; original {chars} chars unavailable]")
}

/// `coldSpillMarkerRef`: 소유 속성 + `isColdSpillRef` 모양 검사.
fn cold_marker_ref<'a>(marker: Option<&'a Map<String, Value>>, path: &str) -> Option<&'a Map<String, Value>> {
    let payloads = marker?.get("payloads")?.as_object()?;
    let r = payloads.get(path)?.as_object()?;
    let ok = r.get("kind").and_then(Value::as_str) == Some("cold_spill")
        && r.get("ref").is_some_and(Value::is_string)
        && matches!(r.get("encoding").and_then(Value::as_str), Some("utf8" | "json"))
        && r.get("originalChars").is_some_and(Value::is_number)
        && r.get("sha256").is_some_and(Value::is_string)
        && r.get("bytes").is_some_and(Value::is_number);
    ok.then_some(r)
}

/// `rehydrateColdSpillRef`: 해시 검증된 블롭을 읽는다. 없거나 해시가 다르면 "unavailable" 문장.
fn rehydrate_cold_ref(reference: &Map<String, Value>, blobs: &Path) -> Value {
    use sha2::{Digest, Sha256};
    let sha = reference.get("sha256").and_then(Value::as_str).unwrap_or("");
    let ref_str = reference.get("ref").and_then(Value::as_str).unwrap_or("");
    let hash = ref_str.strip_prefix("blob:sha256:").unwrap_or(sha);
    let unavailable = || Value::String(cold_unavailable(reference));
    let canonical = hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !canonical {
        return unavailable();
    }
    let Ok(bytes) = fs::read(blobs.join(hash)) else { return unavailable() };
    let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if digest != hash || hash != sha {
        return unavailable();
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if reference.get("encoding").and_then(Value::as_str) == Some("json") {
        return serde_json::from_str::<Value>(&text).unwrap_or_else(|_| unavailable());
    }
    Value::String(text)
}

fn rehydrate_cold_value(value: &Value, marker: Option<&Map<String, Value>>, base: &str, v1: bool, blobs: &Path) -> Value {
    if let Some(reference) = cold_marker_ref(marker, base) {
        return rehydrate_cold_ref(reference, blobs);
    }
    if let Value::Object(map) = value
        && map.get(COLD_SPILL_ARGUMENTS_SENTINEL_KEY) == Some(&Value::Bool(true))
        && let Some(Value::String(ref_path)) = map.get("refPath")
    {
        return match cold_marker_ref(marker, ref_path) {
            Some(reference) => rehydrate_cold_ref(reference, blobs),
            None => value.clone(),
        };
    }
    match value {
        Value::Array(items) => Value::Array(
            items.iter().enumerate().map(|(i, item)| rehydrate_cold_value(item, marker, &cold_join(base, &i.to_string(), v1), v1, blobs)).collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for k in ordered_keys(map) {
                let child = &map[k];
                let new = if k == "evictedContent" { child.clone() } else { rehydrate_cold_value(child, marker, &cold_join(base, k, v1), v1, blobs) };
                out.insert(k.clone(), new);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// `enforceToolCallArgumentObjects`: assistant의 toolCall `arguments`가 객체가 아니면 `recoveryNotice` 객체로 바꾼다.
fn enforce_tool_call_argument_objects(message: &mut Value) {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    let Some(Value::Array(content)) = message.get_mut("content") else { return };
    for block in content {
        let Some(obj) = block.as_object_mut() else { continue };
        if obj.get("type").and_then(Value::as_str) != Some("toolCall") || obj.get("arguments").is_some_and(Value::is_object) {
            continue;
        }
        let notice = match obj.get("arguments") {
            Some(Value::String(s)) => s.clone(),
            other => {
                let kind = match other {
                    None => "undefined",
                    Some(Value::Null) => "null",
                    Some(Value::Bool(_)) => "boolean",
                    Some(Value::Number(_)) => "number",
                    _ => "object",
                };
                format!("[Cold-spill payload for this tool call rehydrated as {kind}, not an object]")
            }
        };
        let mut args = Map::new();
        args.insert("recoveryNotice".into(), Value::String(notice));
        obj.insert("arguments".into(), Value::Object(args));
        obj.insert("incompleteArguments".into(), Value::Bool(true));
        obj.insert("incompleteArgumentsReason".into(), Value::String("malformed".into()));
    }
}

/// `rehydrateColdSpillEntry`.
fn rehydrate_cold_spill_entry(entry: &mut Value, blobs: &Path) {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let marker = entry.get("evictedContent").and_then(Value::as_object).cloned();
    let v1 = marker.as_ref().and_then(|m| m.get("pathEncoding")).and_then(Value::as_str) == Some("v1");
    match kind.as_str() {
        "message" => {
            let Some(message) = entry.get("message") else { return };
            let mut next = rehydrate_cold_value(message, marker.as_ref(), "message", v1, blobs);
            enforce_tool_call_argument_objects(&mut next);
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("message".into(), next);
            }
        }
        "custom_message" => {
            let next = rehydrate_cold_value(entry, marker.as_ref(), "custom_message", v1, blobs);
            *entry = next;
        }
        _ => {}
    }
}

fn stream_session_html<W: Write>(
    sm: &SessionManager,
    mut sink: W,
    state: Option<&ExportState>,
    theme_name: Option<&str>,
    output_for_err: &str,
    source_for_err: &str,
) -> Result<()> {
    let theme_vars = generate_theme_vars(theme_name)?;
    let themed = TEMPLATE.replacen("<theme-vars/>", &format!("<style>:root {{ {theme_vars} }}</style>"), 1);
    let marker = themed.find(SESSION_MARKER).ok_or("HTML export template is missing the session-data marker")?;
    let blobs = Paths::from_env().map(|p| p.blobs_dir()).unwrap_or_default();

    sink.write_all(themed[..marker].as_bytes()).map_err(|e| fs_error(&e, "write", output_for_err))?;
    let mut b64 = Base64StreamWriter::new(sink);
    b64.write_str(&format!("{{\"header\":{},\"entries\":[", session_embed_json(sm.header())))
        .map_err(|e| fs_error(&e, "write", output_for_err))?;

    let mut first = true;
    let mut write_err: Option<String> = None;
    let visit_res = sm.visit_entries_for_export(|entry| {
        if write_err.is_some() {
            return;
        }
        if !first
            && let Err(e) = b64.write_str(",")
        {
            write_err = Some(fs_error(&e, "write", output_for_err));
            return;
        }
        first = false;
        let hydrated = loaded_entry(&entry.raw, &blobs);
        if let Err(e) = b64.write_str(&session_embed_json(&hydrated)) {
            write_err = Some(fs_error(&e, "write", output_for_err));
        }
    });
    if let Some(err) = write_err {
        return Err(err);
    }
    if let Err(e) = visit_res {
        return Err(match e {
            gjc_session::SessionError::SnapshotSourceChanged => format!(
                "Session transcript was replaced or truncated while it was being exported; retry when the session is idle: {source_for_err}"
            ),
            gjc_session::SessionError::Io(io_err) => fs_error(&io_err, "read", source_for_err),
            other => other.to_string(),
        });
    }

    let leaf = sm.leaf_id().map_or(Value::Null, |s| Value::String(s.into()));
    b64.write_str(&format!("],\"leafId\":{}", session_embed_json(&leaf)))
        .map_err(|e| fs_error(&e, "write", output_for_err))?;
    if let Some(st) = state {
        if let Some(sp) = &st.system_prompt {
            b64.write_str(&format!(",\"systemPrompt\":{}", session_embed_json(&Value::String(sp.clone()))))
                .map_err(|e| fs_error(&e, "write", output_for_err))?;
        }
        if let Some(tools) = &st.tools {
            let list: Vec<Value> = tools
                .iter()
                .map(|(n, d)| {
                    let mut m = Map::new();
                    m.insert("name".into(), Value::String(n.clone()));
                    m.insert("description".into(), Value::String(d.clone()));
                    Value::Object(m)
                })
                .collect();
            b64.write_str(&format!(",\"tools\":{}", session_embed_json(&Value::Array(list))))
                .map_err(|e| fs_error(&e, "write", output_for_err))?;
        }
    }
    b64.write_str("}").map_err(|e| fs_error(&e, "write", output_for_err))?;
    let mut sink = b64.finish().map_err(|e| fs_error(&e, "write", output_for_err))?;
    sink.write_all(themed[marker + SESSION_MARKER.len()..].as_bytes())
        .map_err(|e| fs_error(&e, "write", output_for_err))?;
    sink.flush().map_err(|e| fs_error(&e, "write", output_for_err))
}

fn write_session_html_atomically(
    sm: &SessionManager,
    source: &str,
    source_display: &str,
    output: &str,
    state: Option<&ExportState>,
    theme_name: Option<&str>,
) -> Result<()> {
    let (_source_guard, temp_path, temp_file) = open_atomic_descriptors(source, output)?;
    let write_res = {
        let writer = BufWriter::new(temp_file);
        stream_session_html(sm, writer, state, theme_name, output, source_display)
    };
    if let Err(err) = write_res {
        remove_html_export_temp_file(&temp_path);
        return Err(err);
    }
    if let Err(e) = fs::rename(&temp_path, output) {
        remove_html_export_temp_file(&temp_path);
        return Err(fs_error(&e, "rename", output));
    }
    Ok(())
}

fn write_session_html(
    sm: &SessionManager,
    source: &str,
    source_display: &str,
    output: &str,
    state: Option<&ExportState>,
    theme_name: Option<&str>,
) -> Result<()> {
    // A bounded snapshot streams its transcript while writing and can fail midway, so it writes a
    // temp file and renames it over a regular (or missing) output, keeping any previous export.
    if sm.is_bounded_read_only_snapshot() && is_regular_or_missing_output(output)? {
        return write_session_html_atomically(sm, source, source_display, output, state, theme_name);
    }
    let dest = open_descriptors(source, output)?;
    let writer = BufWriter::new(dest);
    stream_session_html(sm, writer, state, theme_name, output, source_display)
}

/// 출력 경로 기본값: `${APP_NAME}-session-${basename(file, ".jsonl")}.html`(현재 디렉터리 기준 상대 경로).
pub fn default_output_path(session_file: &str) -> String {
    let base = Path::new(session_file).file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    format!("{EXPORT_APP_NAME}-session-{}.html", base.strip_suffix(".jsonl").unwrap_or(&base))
}

/// Map `SessionManager::open_read_only_snapshot` errors to exact upstream CLI export messages.
fn map_snapshot_open_error(input: &str, err: gjc_session::SessionError) -> String {
    match err {
        gjc_session::SessionError::Io(e) if is_enoent(&e) => format!("File not found: {input}"),
        gjc_session::SessionError::Io(_) => "Could not open session: read-failed".to_string(),
        gjc_session::SessionError::TranscriptOversized { size } => format!(
            "Session transcript is too large to export ({size} bytes; limit {} bytes): {input}",
            gjc_session::BOUNDED_RESUME_TRANSCRIPT_MAX_BYTES
        ),
        gjc_session::SessionError::BoundedOpenUnsupported { size, reason } => match reason.as_str() {
            "bounded_first_open_descriptor_changed" => format!(
                "Session transcript changed while it was being read ({reason}); retry when the session is idle: {input}"
            ),
            "bounded_scan_unterminated" => format!(
                "Session transcript's last line is incomplete ({reason}): it is still being written, so retry when the session is idle, or an earlier write was interrupted, which retrying does not fix: {input}"
            ),
            _ => format!(
                "Session transcript is too large to export in full ({size} bytes; limit {} bytes) and cannot be streamed ({reason}); only linear, compacted transcripts without patch records can be: {input}",
                gjc_session::EAGER_RESUME_TRANSCRIPT_MAX_BYTES
            ),
        },
        _ => "Could not open session: malformed".to_string(),
    }
}

fn export_from_file_with_eager_cap(input: &str, output: Option<&str>, eager_cap: Option<u64>) -> Result<String> {
    let output_path = output.filter(|o| !o.is_empty()).map_or_else(|| default_output_path(input), str::to_string);
    if !Path::new(input).is_file() {
        return Err(format!("File not found: {input}"));
    }
    assert_export_does_not_alias_source(Path::new(input), Path::new(&output_path))?;
    let sm = open_snapshot_session(input, eager_cap)?;
    // 원본의 `getSessionFile()`은 절대 경로(`path.resolve`)다. 소스 열기 오류 문구에 그대로 나온다.
    let source = std::env::current_dir().map_err(|e| e.to_string())?.join(input);
    write_session_html(&sm, &normalize(&source).to_string_lossy(), input, &output_path, None, None)?;
    Ok(output_path)
}

/// `exportFromFile`: 세션 파일을 HTML로 내보내고 쓴 경로(입력받은 그대로)를 돌려준다.
pub fn export_from_file(input: &str, output: Option<&str>) -> Result<String> {
    export_from_file_with_eager_cap(input, output, None)
}

/// Detached read-only snapshot open (never acquires ownership claims or writes beside source).
/// Verifies the header has `type:"session"` and string `id` (matching `Could not open session: malformed`).
fn open_snapshot_session(input: &str, eager_cap: Option<u64>) -> Result<SessionManager> {
    let file = Path::new(input);
    let sm = match eager_cap {
        Some(cap) => SessionManager::open_read_only_snapshot_with_eager_cap(file, cap),
        None => SessionManager::open_read_only_snapshot(file),
    }
    .map_err(|e| map_snapshot_open_error(input, e))?;
    let header = sm.header();
    if header.get("type").and_then(Value::as_str) != Some("session") || !header.get("id").is_some_and(Value::is_string) {
        return Err("Could not open session: malformed".to_string());
    }
    Ok(sm)
}

/// 세션 호스트의 `session.export_html`(원본 `exportToHtml`, `agent-session.ts` 33311): 메모리의 세션(아직 파일로 쓰지 않은
/// 엔트리 포함)을 HTML로 쓴다. 원본 SDK 표면은 입력 없이 부르므로 경로는 늘 기본값이고, 파일은 **프로세스 현재 디렉터리**에
/// 그 상대 이름으로 만든다. `theme`은 `getCurrentThemeName()`(내장 `red-claw`·`blue-crab`만), `state`는 시스템 프롬프트·도구 목록.
pub fn export_session_to_html(sm: &SessionManager, state: Option<&ExportState>, theme: Option<&str>) -> Result<String> {
    export_session_to_html_at(sm, None, state, theme)
}

/// 대화형 `/export [경로]`(원본 `exportToHtml(outputPath)`): 경로를 주면 그곳에, 없으면 기본 이름으로 쓴다.
pub fn export_session_to_html_at(sm: &SessionManager, output: Option<&str>, state: Option<&ExportState>, theme: Option<&str>) -> Result<String> {
    let source = sm.file().to_string_lossy().into_owned();
    let output_path = output.map_or_else(|| default_output_path(&source), str::to_string);
    write_session_html(sm, &source, &source, &output_path, state, theme)?;
    Ok(output_path)
}

#[cfg(test)]
pub(crate) fn ownership_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::os::unix::fs::PermissionsExt;

    fn small_session(dir: &Path) -> PathBuf {
        let p = dir.join("2026-01-01T00-00-00-000Z_abc.jsonl");
        let lines = [
            r#"{"type":"session","version":5,"id":"abc","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/x"}"#,
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"안녕 api_key=abc123 끝","n":1.0}}"#,
        ];
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn decode_data(html: &str) -> Value {
        let tag = r#"<script id="session-data" type="application/json">"#;
        let start = html.find(tag).unwrap() + tag.len();
        let end = html[start..].find("</script>").unwrap() + start;
        let bytes = base64::engine::general_purpose::STANDARD.decode(&html[start..end]).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn 템플릿_자리_치환과_세션_데이터_인코딩() {
        let dir = tempfile::tempdir().unwrap();
        let file = small_session(dir.path());
        let sm = SessionManager::open(&file).unwrap();
        let entries: Vec<Value> = sm.entries().iter().map(|e| (*e.raw).clone()).collect();
        let html = render_html(sm.header(), &entries, sm.leaf_id(), None, Some("red-claw")).unwrap();
        assert!(!html.contains("<template-css/>") && !html.contains("<template-js/>") && !html.contains("<theme-vars/>"));
        assert!(!html.contains(SESSION_MARKER));
        assert!(html.contains("<style>:root { --accent: #ff6a3d;"));
        assert!(html.contains("--body-bg: #110b0b; --container-bg: #1b1010; --info-bg: #2a1515;"));
        let data = decode_data(&html);
        assert_eq!(data["header"]["id"], "abc");
        assert_eq!(data["leafId"], "m1");
        assert!(data.get("systemPrompt").is_none());
        // 자격증명은 가려지고, 숫자는 JS 표기(`1.0` → `1`)로 다시 쓰인다.
        let msg = &data["entries"][0]["message"];
        assert_eq!(msg["content"], "안녕 api_key=«redacted»");
        let raw = base64::engine::general_purpose::STANDARD.decode(html.split(r#"type="application/json">"#).nth(1).unwrap().split("</script>").next().unwrap()).unwrap();
        assert!(String::from_utf8(raw).unwrap().contains(r#""n":1}"#));
    }

    #[test]
    fn 호스트_상태는_시스템_프롬프트와_도구를_순서대로_붙인다() {
        let state = ExportState { system_prompt: Some("sys".into()), tools: Some(vec![("bash".into(), "d".into())]) };
        let html = render_html(&serde_json::json!({"type":"session"}), &[], None, Some(&state), Some("red-claw")).unwrap();
        let data = decode_data(&html);
        let keys: Vec<&String> = data.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["header", "entries", "leafId", "systemPrompt", "tools"]);
        assert_eq!(data["leafId"], Value::Null);
        assert_eq!(data["tools"][0]["name"], "bash");
    }

    #[test]
    fn 출력_경로_기본값과_권한() {
        assert_eq!(default_output_path("/a/b/2026_abc.jsonl"), "gjc-session-2026_abc.html");
        assert_eq!(default_output_path("x.txt"), "gjc-session-x.txt.html");
        let dir = tempfile::tempdir().unwrap();
        let file = small_session(dir.path());
        let out = dir.path().join("o.html");
        // 이미 있던 느슨한 권한 파일도 0600으로 조이고 내용을 비운 뒤 쓴다.
        fs::write(&out, "x".repeat(1_000_000)).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o644)).unwrap();
        let written = export_from_file(&file.to_string_lossy(), Some(&out.to_string_lossy())).unwrap();
        assert_eq!(written, out.to_string_lossy());
        assert_eq!(fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
        let html = fs::read_to_string(&out).unwrap();
        assert!(html.starts_with("<!DOCTYPE html>") && html.ends_with("</html>\n"));
        let new = dir.path().join("n.html");
        export_from_file(&file.to_string_lossy(), Some(&new.to_string_lossy())).unwrap();
        assert_eq!(fs::metadata(&new).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn 오류_문구() {
        let dir = tempfile::tempdir().unwrap();
        let file = small_session(dir.path());
        let f = file.to_string_lossy().into_owned();
        assert_eq!(export_from_file("/nonexistent/x.jsonl", None).unwrap_err(), "File not found: /nonexistent/x.jsonl");
        assert_eq!(export_from_file(&f, Some(&f)).unwrap_err(), "HTML export output must not overwrite the source transcript");
        let bad = dir.path().join("bad.jsonl");
        fs::write(&bad, "garbage\n").unwrap();
        assert_eq!(export_from_file(&bad.to_string_lossy(), Some("/tmp/never.html")).unwrap_err(), "Could not open session: malformed");
        let missing = dir.path().join("no/dir/o.html").to_string_lossy().into_owned();
        assert_eq!(export_from_file(&f, Some(&missing)).unwrap_err(), format!("ENOENT: no such file or directory, open '{missing}'"));
    }

    #[test]
    fn js_숫자_표기() {
        assert_eq!(js_number(1.0), "1");
        assert_eq!(js_number(-0.0), "0");
        assert_eq!(js_number(0.5), "0.5");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1e-7), "1e-7");
        assert_eq!(js_number(123456789012345680000.0), "123456789012345680000");
        assert_eq!(js_number(1.5e-7), "1.5e-7");
    }

    #[test]
    fn 정수_키는_앞으로_정렬() {
        let v: Value = serde_json::from_str(r#"{"b":1,"2":2,"a":3,"1":4}"#).unwrap();
        let mut s = String::new();
        emit_json(&v, &mut s);
        assert_eq!(s, r#"{"1":4,"2":2,"b":1,"a":3}"#);
    }

    #[test]
    fn 가림_키_충돌과_헤더_값() {
        let v: Value = serde_json::from_str(r#"{"name":"authorization","value":"x"}"#).unwrap();
        assert_eq!(session_embed_json(&v), r#"{"name":"authorization","value":"«redacted»"}"#);
        let v: Value = serde_json::from_str(r#"["api_key","s3cr3t","plain","ok"]"#).unwrap();
        assert_eq!(session_embed_json(&v), r#"["api_key","«redacted»","plain","ok"]"#);
    }

    #[test]
    fn css_축소_규칙() {
        assert_eq!(minify_css("/* c */ a  {\n color : red ;\n}\n"), "a{color:red;}");
    }

    #[test]
    fn bounded_snapshot_exports_atomically_and_leaves_no_temp_or_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let file = small_session(dir.path());
        let out = dir.path().join("bounded.html");
        fs::write(&out, "previous-export").unwrap();

        // Force the bounded streaming snapshot path with a 1-byte eager cap.
        let written = export_from_file_with_eager_cap(&file.to_string_lossy(), Some(&out.to_string_lossy()), Some(1)).unwrap();
        assert_eq!(written, out.to_string_lossy());
        assert_eq!(fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);

        let html = fs::read_to_string(&out).unwrap();
        let data = decode_data(&html);
        assert_eq!(data["header"]["id"], "abc");
        assert_eq!(data["entries"][0]["message"]["content"], "안녕 api_key=«redacted»");

        // No leftover sibling `.tmp` files and no sidecar dir created beside source.
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "unexpected temp file: {names:?}");
        assert!(!dir.path().join("2026-01-01T00-00-00-000Z_abc").exists());
    }

    #[test]
    fn bounded_snapshot_source_change_preserves_existing_output_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let file = small_session(dir.path());
        let out = dir.path().join("existing.html");
        fs::write(&out, "keep-previous-export").unwrap();

        let sm = SessionManager::open_read_only_snapshot_with_eager_cap(&file, 1).unwrap();
        assert!(sm.is_bounded_read_only_snapshot());
        // Truncate the source transcript before writing so export detects SnapshotSourceChanged.
        fs::write(&file, "{}\n").unwrap();

        let err = write_session_html(&sm, &file.to_string_lossy(), "src.jsonl", &out.to_string_lossy(), None, None).unwrap_err();
        assert_eq!(
            err,
            "Session transcript was replaced or truncated while it was being exported; retry when the session is idle: src.jsonl"
        );
        // Existing export is untouched and no sibling `.tmp` file remains.
        assert_eq!(fs::read_to_string(&out).unwrap(), "keep-previous-export");
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "unexpected temp file: {names:?}");
    }

    #[test]
    fn snapshot_error_messages_match_upstream() {
        assert_eq!(
            map_snapshot_open_error("big.jsonl", gjc_session::SessionError::TranscriptOversized { size: 999 }),
            format!(
                "Session transcript is too large to export (999 bytes; limit {} bytes): big.jsonl",
                gjc_session::BOUNDED_RESUME_TRANSCRIPT_MAX_BYTES
            )
        );
        assert_eq!(
            map_snapshot_open_error(
                "busy.jsonl",
                gjc_session::SessionError::BoundedOpenUnsupported {
                    size: 200,
                    reason: "bounded_first_open_descriptor_changed".into(),
                }
            ),
            "Session transcript changed while it was being read (bounded_first_open_descriptor_changed); retry when the session is idle: busy.jsonl"
        );
        assert_eq!(
            map_snapshot_open_error(
                "cut.jsonl",
                gjc_session::SessionError::BoundedOpenUnsupported {
                    size: 200,
                    reason: "bounded_scan_unterminated".into(),
                }
            ),
            "Session transcript's last line is incomplete (bounded_scan_unterminated): it is still being written, so retry when the session is idle, or an earlier write was interrupted, which retrying does not fix: cut.jsonl"
        );
        assert_eq!(
            map_snapshot_open_error(
                "patched.jsonl",
                gjc_session::SessionError::BoundedOpenUnsupported {
                    size: 200,
                    reason: "has_patch_records".into(),
                }
            ),
            format!(
                "Session transcript is too large to export in full (200 bytes; limit {} bytes) and cannot be streamed (has_patch_records); only linear, compacted transcripts without patch records can be: patched.jsonl",
                gjc_session::EAGER_RESUME_TRANSCRIPT_MAX_BYTES
            )
        );
    }
}

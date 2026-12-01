//! 테마 JSON 검증·변수 해석(원본 theme.ts의 zod 스키마 `themeJsonSchema`, `resolveVarRefs`, `resolveThemeColors`).
//! 오류 문구는 zod 4(4.6.x)의 메시지를 그대로 따른다.

use serde_json::Value;

use crate::theme_keys::THEME_COLOR_KEYS;

/// 색 값: 문자열(`#rrggbb`·변수 이름·빈 문자열) 또는 256색 번호.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColorValue {
    Str(String),
    Num(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolPreset {
    Unicode,
    Nerd,
    Ascii,
}

impl SymbolPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolPreset::Unicode => "unicode",
            SymbolPreset::Nerd => "nerd",
            SymbolPreset::Ascii => "ascii",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unicode" => Some(Self::Unicode),
            "nerd" => Some(Self::Nerd),
            "ascii" => Some(Self::Ascii),
            _ => None,
        }
    }
}

/// 내보내기 섹션(`export`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportJson {
    pub page_bg: Option<ColorValue>,
    pub card_bg: Option<ColorValue>,
    pub info_bg: Option<ColorValue>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolsJson {
    pub preset: Option<SymbolPreset>,
    pub overrides: Vec<(String, String)>,
}

/// 검증을 통과한 테마 JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeJson {
    pub name: String,
    pub vars: Vec<(String, ColorValue)>,
    /// `THEME_COLOR_KEYS` 순서.
    pub colors: Vec<(String, ColorValue)>,
    pub export: Option<ExportJson>,
    pub symbols: Option<SymbolsJson>,
}

fn zod_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

struct Issues(Vec<String>);

impl Issues {
    fn push(&mut self, path: &[&str], msg: impl Into<String>) {
        let p = if path.is_empty() { "/".to_string() } else { format!("/{}", path.join("/")) };
        self.0.push(format!("  - {p}: {}", msg.into()));
    }
    fn expected(&mut self, path: &[&str], what: &str, got: &Value) {
        self.push(path, format!("Invalid input: expected {what}, received {}", zod_type(got)));
    }
}

/// `z.union([z.string(), z.number().int().min(0).max(255)])`.
/// 정수 범위를 벗어난 수만 해당 가지의 오류가 드러나고, 나머지 불일치는 `Invalid input`이다.
fn check_color(v: &Value, path: &[&str], issues: &mut Issues) -> Option<ColorValue> {
    match v {
        Value::String(s) => Some(ColorValue::Str(s.clone())),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.fract() == 0.0 && f.is_finite() {
                if f < 0.0 {
                    issues.push(path, "Too small: expected number to be >=0");
                    None
                } else if f > 255.0 {
                    issues.push(path, "Too big: expected number to be <=255");
                    None
                } else {
                    Some(ColorValue::Num(f as u8))
                }
            } else {
                issues.push(path, "Invalid input");
                None
            }
        }
        _ => {
            issues.push(path, "Invalid input");
            None
        }
    }
}

fn check_record_colors(v: &Value, path: &[&str], issues: &mut Issues) -> Vec<(String, ColorValue)> {
    let Some(obj) = v.as_object() else {
        issues.expected(path, "record", v);
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, val) in obj {
        let mut p = path.to_vec();
        p.push(k);
        if let Some(c) = check_color(val, &p, issues) {
            out.push((k.clone(), c));
        }
    }
    out
}

fn check_optional_color(obj: &serde_json::Map<String, Value>, key: &str, path: &[&str], issues: &mut Issues) -> Option<ColorValue> {
    let v = obj.get(key)?;
    let mut p = path.to_vec();
    p.push(key);
    check_color(v, &p, issues)
}

/// 원본 `themeJsonSchema.safeParse`. 실패하면 "  - /경로: 메시지" 줄 목록.
pub fn parse_theme_json(value: &Value) -> Result<ThemeJson, Vec<String>> {
    let mut issues = Issues(Vec::new());
    let Some(obj) = value.as_object() else {
        issues.expected(&[], "object", value);
        return Err(issues.0);
    };

    if let Some(s) = obj.get("$schema")
        && !s.is_string()
    {
        issues.expected(&["$schema"], "string", s);
    }
    let name = match obj.get("name") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            issues.expected(&["name"], "string", other);
            None
        }
        None => {
            issues.push(&["name"], "Invalid input: expected string, received undefined");
            None
        }
    };
    let vars = match obj.get("vars") {
        Some(v) => check_record_colors(v, &["vars"], &mut issues),
        None => Vec::new(),
    };

    let mut colors = Vec::new();
    match obj.get("colors") {
        None => issues.push(&["colors"], "Invalid input: expected object, received undefined"),
        Some(Value::Object(c)) => {
            for key in THEME_COLOR_KEYS {
                match c.get(key) {
                    None => issues.push(&["colors", key], "Invalid input"),
                    Some(v) => {
                        if let Some(cv) = check_color(v, &["colors", key], &mut issues) {
                            colors.push((key.to_string(), cv));
                        }
                    }
                }
            }
        }
        Some(other) => issues.expected(&["colors"], "object", other),
    }

    let export = match obj.get("export") {
        None => None,
        Some(Value::Object(e)) => Some(ExportJson {
            page_bg: check_optional_color(e, "pageBg", &["export"], &mut issues),
            card_bg: check_optional_color(e, "cardBg", &["export"], &mut issues),
            info_bg: check_optional_color(e, "infoBg", &["export"], &mut issues),
        }),
        Some(other) => {
            issues.expected(&["export"], "object", other);
            None
        }
    };

    let symbols = match obj.get("symbols") {
        None => None,
        Some(Value::Object(s)) => {
            let mut out = SymbolsJson::default();
            if let Some(p) = s.get("preset") {
                match p.as_str().and_then(SymbolPreset::parse) {
                    Some(pr) => out.preset = Some(pr),
                    None => issues.push(&["symbols", "preset"], "Invalid option: expected one of \"unicode\"|\"nerd\"|\"ascii\""),
                }
            }
            if let Some(o) = s.get("overrides") {
                match o.as_object() {
                    None => issues.expected(&["symbols", "overrides"], "record", o),
                    Some(m) => {
                        for (k, v) in m {
                            match v.as_str() {
                                Some(sv) => out.overrides.push((k.clone(), sv.to_string())),
                                None => issues.expected(&["symbols", "overrides", k], "string", v),
                            }
                        }
                    }
                }
            }
            Some(out)
        }
        Some(other) => {
            issues.expected(&["symbols"], "object", other);
            None
        }
    };

    if !issues.0.is_empty() {
        return Err(issues.0);
    }
    Ok(ThemeJson { name: name.unwrap_or_default(), vars, colors, export, symbols })
}

/// 원본 로드 실패 메시지(`Invalid theme "이름":` + `Other errors`).
pub fn invalid_theme_message(name: &str, other_errors: &[String]) -> String {
    format!("Invalid theme \"{name}\":\n\n\nOther errors:\n{}", other_errors.join("\n"))
}

fn lookup<'a>(vars: &'a [(String, ColorValue)], key: &str) -> Option<&'a ColorValue> {
    // 자바스크립트 객체에서는 같은 키가 나중 값으로 덮인다.
    vars.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// 원본 `resolveVarRefs`.
pub fn resolve_var_refs(value: &ColorValue, vars: &[(String, ColorValue)], visited: &mut Vec<String>) -> Result<ColorValue, String> {
    let s = match value {
        ColorValue::Num(_) => return Ok(value.clone()),
        ColorValue::Str(s) => s,
    };
    if s.is_empty() || s.starts_with('#') {
        return Ok(value.clone());
    }
    if visited.iter().any(|v| v == s) {
        return Err(format!("Circular variable reference detected: {s}"));
    }
    let Some(next) = lookup(vars, s) else {
        return Err(format!("Variable reference not found: {s}"));
    };
    visited.push(s.clone());
    resolve_var_refs(next, vars, visited)
}

/// 원본 `resolveThemeColors`: 모든 색 값의 변수 참조를 푼다(첫 오류에서 멈춘다).
pub fn resolve_theme_colors(colors: &[(String, ColorValue)], vars: &[(String, ColorValue)]) -> Result<Vec<(String, ColorValue)>, String> {
    colors.iter().map(|(k, v)| Ok((k.clone(), resolve_var_refs(v, vars, &mut Vec::new())?))).collect()
}

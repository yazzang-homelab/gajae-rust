//! 테마(원본 `modes/theme/theme.ts`의 `Theme` 클래스, 테마 로드·생성, 내보내기 색 해석).

use std::path::Path;

use serde_json::Value;

use crate::chalk;
use crate::color::{self, ColorMode, ansi256_to_hex};
use crate::symbol_data::{self, LANG_MAP, SYMBOL_KEYS};
use crate::theme_json::{ColorValue, SymbolPreset, ThemeJson, invalid_theme_message, parse_theme_json, resolve_theme_colors, resolve_var_refs};
use crate::theme_keys::{THEME_COLOR_KEYS, ThemeBg, ThemeColor};

pub use crate::symbol_groups::*;

/// 스피너 종류(원본 `SpinnerType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpinnerType {
    Status,
    Activity,
}

fn symbol_index(key: &str) -> Option<usize> {
    SYMBOL_KEYS.iter().position(|k| *k == key)
}

fn preset_table(preset: SymbolPreset) -> &'static [&'static str; SYMBOL_KEYS.len()] {
    match preset {
        SymbolPreset::Unicode => &symbol_data::UNICODE_SYMBOLS,
        SymbolPreset::Nerd => &symbol_data::NERD_SYMBOLS,
        SymbolPreset::Ascii => &symbol_data::ASCII_SYMBOLS,
    }
}

fn fg_ansi(color: &ColorValue, mode: ColorMode) -> Result<String, String> {
    match color {
        ColorValue::Str(s) if s.is_empty() => Ok("\x1b[39m".into()),
        ColorValue::Num(n) => Ok(format!("\x1b[38;5;{n}m")),
        ColorValue::Str(s) => color::color_to_ansi(s, mode),
    }
}

fn bg_ansi(color: &ColorValue, mode: ColorMode) -> Result<String, String> {
    match color {
        ColorValue::Str(s) if s.is_empty() => Ok("\x1b[49m".into()),
        ColorValue::Num(n) => Ok(format!("\x1b[48;5;{n}m")),
        ColorValue::Str(s) => Ok(color::color_to_ansi(s, mode)?.replacen("\x1b[38;", "\x1b[48;", 1)),
    }
}

/// 해석이 끝난 색과 기호를 담은 테마.
#[derive(Clone, Debug)]
pub struct Theme {
    fg_colors: Vec<Option<String>>,
    bg_colors: Vec<Option<String>>,
    symbols: Vec<String>,
    svg_palette: Vec<(String, String)>,
    mode: ColorMode,
    symbol_preset: SymbolPreset,
}

impl Theme {
    /// 원본 생성자. `fg`·`bg`는 해석된 색(변수 참조가 풀린 값)이며 순서대로 ANSI로 바꾼다.
    pub fn new(
        fg: &[(String, ColorValue)],
        bg: &[(String, ColorValue)],
        mode: ColorMode,
        symbol_preset: SymbolPreset,
        symbol_overrides: &[(String, String)],
    ) -> Result<Theme, String> {
        // svgColorValues = { ...fg, ...bg }
        let mut svg_values: Vec<(&str, &ColorValue)> = Vec::new();
        for (k, v) in fg.iter().chain(bg.iter()) {
            if let Some(slot) = svg_values.iter_mut().find(|(sk, _)| *sk == k.as_str()) {
                slot.1 = v;
            } else {
                svg_values.push((k, v));
            }
        }
        let get = |k: &str| svg_values.iter().find(|(sk, _)| *sk == k).map(|(_, v)| *v);

        let mut fg_colors = vec![None; ThemeColor::ALL.len()];
        for (k, v) in fg {
            let ansi = fg_ansi(v, mode)?;
            if let Some(c) = ThemeColor::parse(k) {
                fg_colors[c.index()] = Some(ansi);
            }
        }
        let foreground = match get("text") {
            Some(ColorValue::Num(n)) => ansi256_to_hex(*n),
            Some(ColorValue::Str(s)) if !s.is_empty() => s.clone(),
            _ => "#e5e5e7".to_string(),
        };
        let mut svg_palette = vec![("fg".to_string(), foreground.clone())];
        for key in THEME_COLOR_KEYS {
            let value = match get(key) {
                Some(ColorValue::Num(n)) => ansi256_to_hex(*n),
                Some(ColorValue::Str(s)) if !s.is_empty() => s.clone(),
                _ => foreground.clone(),
            };
            svg_palette.push((key.to_string(), value));
        }
        let mut bg_colors = vec![None; ThemeBg::ALL.len()];
        for (k, v) in bg {
            let ansi = bg_ansi(v, mode)?;
            if let Some(c) = ThemeBg::parse(k) {
                bg_colors[c.index()] = Some(ansi);
            }
        }
        let mut symbols: Vec<String> = preset_table(symbol_preset).iter().map(|s| s.to_string()).collect();
        for (k, v) in symbol_overrides {
            if let Some(i) = symbol_index(k) {
                symbols[i] = v.clone();
            }
        }
        Ok(Theme { fg_colors, bg_colors, symbols, svg_palette, mode, symbol_preset })
    }

    /// 전경색으로 글을 감싼다(끝에 `ESC[39m`).
    pub fn fg(&self, color: ThemeColor, text: &str) -> String {
        format!("{}{text}\x1b[39m", self.get_fg_ansi(color))
    }

    /// 배경색으로 글을 감싼다(끝에 `ESC[49m`).
    pub fn bg(&self, color: ThemeBg, text: &str) -> String {
        format!("{}{text}\x1b[49m", self.get_bg_ansi(color))
    }

    pub fn bold(&self, text: &str) -> String {
        chalk::bold(text)
    }
    pub fn italic(&self, text: &str) -> String {
        chalk::italic(text)
    }
    pub fn underline(&self, text: &str) -> String {
        chalk::underline(text)
    }
    pub fn strikethrough(&self, text: &str) -> String {
        chalk::strikethrough(text)
    }
    pub fn inverse(&self, text: &str) -> String {
        chalk::inverse(text)
    }

    pub fn get_fg_ansi(&self, color: ThemeColor) -> &str {
        match &self.fg_colors[color.index()] {
            Some(a) => a,
            None => panic!("Unknown theme color: {}", color.as_str()),
        }
    }

    pub fn get_bg_ansi(&self, color: ThemeBg) -> &str {
        match &self.bg_colors[color.index()] {
            Some(a) => a,
            None => panic!("Unknown theme background color: {}", color.as_str()),
        }
    }

    pub fn get_svg_palette(&self) -> &[(String, String)] {
        &self.svg_palette
    }

    pub fn get_color_mode(&self) -> ColorMode {
        self.mode
    }

    /// 생각 수준별 테두리 색 키(원본 `getThinkingBorderColor`가 고르는 색). 모르는 수준은 `off`.
    pub fn thinking_border_color(level: &str) -> ThemeColor {
        match level {
            "minimal" => ThemeColor::ThinkingMinimal,
            "low" => ThemeColor::ThinkingLow,
            "medium" => ThemeColor::ThinkingMedium,
            "high" => ThemeColor::ThinkingHigh,
            "xhigh" | "max" => ThemeColor::ThinkingXhigh,
            _ => ThemeColor::ThinkingOff,
        }
    }

    pub fn get_thinking_border_color(&self, level: &str, text: &str) -> String {
        self.fg(Self::thinking_border_color(level), text)
    }

    pub fn get_bash_mode_border_color(&self, text: &str) -> String {
        self.fg(ThemeColor::BashMode, text)
    }

    pub fn get_python_mode_border_color(&self, text: &str) -> String {
        self.fg(ThemeColor::PythonMode, text)
    }

    /// 기호 값. 모르는 키는 원본 타입 검사가 막는 오류라 패닉한다.
    pub fn symbol(&self, key: &str) -> &str {
        match symbol_index(key) {
            Some(i) => &self.symbols[i],
            None => panic!("Unknown symbol key: {key}"),
        }
    }

    pub fn styled_symbol(&self, key: &str, color: ThemeColor) -> String {
        self.fg(color, self.symbol(key))
    }

    pub fn get_symbol_preset(&self) -> SymbolPreset {
        self.symbol_preset
    }

    pub fn get_spinner_frames(&self, kind: SpinnerType) -> Vec<String> {
        use symbol_data::*;
        let f: &[&str] = match (self.symbol_preset, kind) {
            (SymbolPreset::Unicode, SpinnerType::Status) => &SPINNER_UNICODE_STATUS,
            (SymbolPreset::Unicode, SpinnerType::Activity) => &SPINNER_UNICODE_ACTIVITY,
            (SymbolPreset::Nerd, SpinnerType::Status) => &SPINNER_NERD_STATUS,
            (SymbolPreset::Nerd, SpinnerType::Activity) => &SPINNER_NERD_ACTIVITY,
            (SymbolPreset::Ascii, SpinnerType::Status) => &SPINNER_ASCII_STATUS,
            (SymbolPreset::Ascii, SpinnerType::Activity) => &SPINNER_ASCII_ACTIVITY,
        };
        f.iter().map(|s| s.to_string()).collect()
    }

    /// 기본(상태) 스피너 프레임.
    pub fn spinner_frames(&self) -> Vec<String> {
        self.get_spinner_frames(SpinnerType::Status)
    }

    /// 언어 이름에 맞는 아이콘(원본 `getLangIcon`).
    pub fn get_lang_icon(&self, lang: Option<&str>) -> &str {
        let default = self.symbol("lang.default");
        let Some(lang) = lang.filter(|l| !l.is_empty()) else {
            return default;
        };
        let normalized = js_lower(lang);
        match LANG_MAP.iter().find(|(k, _)| *k == normalized) {
            Some((_, key)) => self.symbol(key),
            None => default,
        }
    }
}

/// `String.prototype.toLowerCase`(유니코드 전체 소문자화).
fn js_lower(s: &str) -> String {
    s.to_lowercase()
}

// ── 테마 로드 ──

/// 내장 테마(원본 `defaultThemes`, 삽입 순서).
const BUILTIN: [(&str, &str); 7] = [
    ("blue-crab", include_str!("../themes/blue-crab.json")),
    ("claude-code", include_str!("../themes/claude-code.json")),
    ("codex", include_str!("../themes/codex.json")),
    ("gruvbox-dark", include_str!("../themes/gruvbox-dark.json")),
    ("opencode", include_str!("../themes/opencode.json")),
    ("ouroboros", include_str!("../themes/ouroboros.json")),
    ("red-claw", include_str!("../themes/red-claw.json")),
];

pub fn builtin_theme_names() -> Vec<&'static str> {
    BUILTIN.iter().map(|(n, _)| *n).collect()
}

fn builtin_theme_json(name: &str) -> Option<ThemeJson> {
    let (_, raw) = BUILTIN.iter().find(|(n, _)| *n == name)?;
    // 내장 JSON은 빌드 시점에 검증되는 자산이다. 깨지면 개발 중 시험이 바로 잡는다.
    let value: Value = serde_json::from_str(raw).expect("내장 테마 JSON 파싱");
    let mut json = parse_theme_json(&value).expect("내장 테마 JSON 검증");
    // 내장 테마는 zod를 거치지 않으므로 색이 파일에 적힌 순서 그대로, 스키마에 없는 키까지 남는다.
    json.colors = value["colors"]
        .as_object()
        .expect("colors 객체")
        .iter()
        .map(|(k, v)| {
            let cv = match v {
                Value::String(s) => ColorValue::Str(s.clone()),
                Value::Number(n) => ColorValue::Num(n.as_u64().expect("256색 번호") as u8),
                _ => panic!("내장 테마 색 형식"),
            };
            (k.clone(), cv)
        })
        .collect();
    Some(json)
}

/// 사용자 테마 폴더(`<에이전트 디렉터리>/themes`)에서 쓸 수 있는 이름들을 모은다(원본 `getAvailableThemes`).
pub fn get_available_themes(custom_themes_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = BUILTIN.iter().map(|(n, _)| n.to_string()).collect();
    if let Ok(rd) = std::fs::read_dir(custom_themes_dir) {
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = f.strip_suffix(".json")
                && !names.iter().any(|n| n == stem)
            {
                names.push(stem.to_string());
            }
        }
    }
    // JS 기본 정렬: UTF-16 코드 단위 순
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    names
}

/// 테마 이름과 파일 경로(내장은 경로 없음).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeInfo {
    pub name: String,
    pub path: Option<std::path::PathBuf>,
}

/// 원본 `getAvailableThemesWithPaths`(이름 `localeCompare` 정렬은 코드 포인트 순으로 근사하지 않고,
/// ICU 비교가 필요한 이름이 없는 ASCII 이름에 대해 같은 결과를 내는 대소문자 무시 비교를 쓴다).
pub fn get_available_themes_with_paths(custom_themes_dir: &Path) -> Vec<ThemeInfo> {
    let mut out: Vec<ThemeInfo> = BUILTIN.iter().map(|(n, _)| ThemeInfo { name: n.to_string(), path: None }).collect();
    if let Ok(rd) = std::fs::read_dir(custom_themes_dir) {
        for e in rd.flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = f.strip_suffix(".json")
                && !out.iter().any(|t| t.name == stem)
            {
                out.push(ThemeInfo { name: stem.to_string(), path: Some(custom_themes_dir.join(&f)) });
            }
        }
    }
    out.sort_by(|a, b| locale_compare(&a.name, &b.name));
    out
}

/// ASCII 이름 범위의 `localeCompare`: 영숫자 먼저 비교(대소문자 무시), 구두점은 앞, 동률이면 소문자가 앞.
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    fn key(s: &str) -> Vec<(u8, char)> {
        // ICU 기본 순서: 공백·구두점 < 숫자 < 문자
        s.chars()
            .map(|c| {
                let class = if c.is_alphabetic() {
                    2
                } else if c.is_numeric() {
                    1
                } else {
                    0
                };
                (class, c.to_lowercase().next().unwrap_or(c))
            })
            .collect()
    }
    key(a).cmp(&key(b)).then_with(|| {
        // 같으면 소문자가 대문자보다 앞
        let ka: Vec<bool> = a.chars().map(|c| c.is_uppercase()).collect();
        let kb: Vec<bool> = b.chars().map(|c| c.is_uppercase()).collect();
        ka.cmp(&kb)
    })
}

/// 원본 `loadThemeJson`: 내장 → 사용자 폴더 파일 순.
pub fn load_theme_json(name: &str, custom_themes_dir: &Path) -> Result<ThemeJson, String> {
    if let Some(j) = builtin_theme_json(name) {
        return Ok(j);
    }
    let path = custom_themes_dir.join(format!("{name}.json"));
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("Theme not found: {name}")),
        Err(e) => return Err(e.to_string()),
    };
    let json: Value = serde_json::from_str(&content).map_err(|e| format!("Failed to parse theme {name}: SyntaxError: {e}"))?;
    parse_theme_json(&json).map_err(|issues| invalid_theme_message(name, &issues))
}

/// 테마 생성 옵션(원본 `CreateThemeOptions`).
#[derive(Clone, Copy, Debug, Default)]
pub struct CreateThemeOptions {
    pub mode: Option<ColorMode>,
    pub symbol_preset_override: Option<SymbolPreset>,
    pub color_blind_mode: bool,
}

/// 원본 `detectColorMode`.
pub fn detect_color_mode(env: &dyn Fn(&str) -> Option<String>) -> ColorMode {
    let truthy = |k: &str| env(k).filter(|v| !v.is_empty());
    if matches!(truthy("COLORTERM").as_deref(), Some("truecolor") | Some("24bit")) {
        return ColorMode::Truecolor;
    }
    if truthy("WT_SESSION").is_some() {
        return ColorMode::Truecolor;
    }
    let term = env("TERM").unwrap_or_default();
    if term == "dumb" || term.is_empty() || term == "linux" {
        return ColorMode::Color256;
    }
    ColorMode::Truecolor
}

/// 원본 색맹 모드의 색조 보정(`{ h: 60, s: 0.71 }`).
const COLORBLIND_H: f64 = 60.0;
const COLORBLIND_S: f64 = 0.71;

/// 원본 `createTheme`.
pub fn create_theme(json: &ThemeJson, options: CreateThemeOptions, env: &dyn Fn(&str) -> Option<String>) -> Result<Theme, String> {
    let mode = options.mode.unwrap_or_else(|| detect_color_mode(env));
    let mut resolved = resolve_theme_colors(&json.colors, &json.vars)?;
    if options.color_blind_mode
        && let Some((_, v)) = resolved.iter_mut().find(|(k, _)| k == "toolDiffAdded")
        && let ColorValue::Str(s) = v
        && s.starts_with('#')
    {
        *s = color::adjust_hsv(s, Some(COLORBLIND_H), Some(COLORBLIND_S), None);
    }
    let mut fg = Vec::new();
    let mut bg = Vec::new();
    for (k, v) in resolved {
        if ThemeBg::parse(&k).is_some() {
            bg.push((k, v));
        } else {
            fg.push((k, v));
        }
    }
    let preset = options.symbol_preset_override.or(json.symbols.as_ref().and_then(|s| s.preset)).unwrap_or(SymbolPreset::Unicode);
    let overrides: &[(String, String)] = json.symbols.as_ref().map(|s| s.overrides.as_slice()).unwrap_or(&[]);
    Theme::new(&fg, &bg, mode, preset, overrides)
}

/// 이름으로 로드해 테마를 만든다(원본 `loadTheme`).
pub fn load_theme(name: &str, custom_themes_dir: &Path, options: CreateThemeOptions, env: &dyn Fn(&str) -> Option<String>) -> Result<Theme, String> {
    create_theme(&load_theme_json(name, custom_themes_dir)?, options, env)
}

// ── 내보내기·밝기 판정 ──

/// 원본 `isThemeJsonLight`: `userMessageBg`의 상대 휘도가 0.5를 넘으면 밝은 테마.
pub fn is_theme_json_light(json: &ThemeJson) -> bool {
    let Some((_, ub)) = json.colors.iter().find(|(k, _)| k == "userMessageBg") else {
        return false;
    };
    let Ok(ColorValue::Str(s)) = resolve_var_refs(ub, &json.vars, &mut Vec::new()) else {
        return false;
    };
    if !s.starts_with('#') || s.chars().count() != 7 {
        return false;
    }
    let part = |a: usize, b: usize| -> f64 {
        let t: String = s.chars().skip(a).take(b - a).collect();
        let digits: String = t.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if digits.is_empty() { f64::NAN } else { u32::from_str_radix(&digits, 16).map(f64::from).unwrap_or(f64::NAN) / 255.0 }
    };
    let (r, g, b) = (part(1, 3), part(3, 5), part(5, 7));
    0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5
}

/// 원본 `isLightTheme(themeName, agentDir)`: 내장 아니면 사용자 폴더 파일을 읽는다(실패는 `false`).
/// 사용자 파일은 스키마 검증 없이 읽으므로 필요한 필드만 직접 꺼낸다.
pub fn is_light_theme(theme_name: Option<&str>, custom_themes_dir: &Path) -> bool {
    let name = theme_name.unwrap_or("red-claw");
    if let Some(j) = builtin_theme_json(name) {
        return is_theme_json_light(&j);
    }
    let Ok(content) = std::fs::read_to_string(custom_themes_dir.join(format!("{name}.json"))) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&content) else {
        return false;
    };
    let to_cv = |x: &Value| match x {
        Value::String(s) => Some(ColorValue::Str(s.clone())),
        Value::Number(n) => n.as_u64().filter(|n| *n <= 255).map(|n| ColorValue::Num(n as u8)),
        _ => None,
    };
    let vars: Vec<(String, ColorValue)> = v.get("vars").and_then(|x| x.as_object()).map(|o| o.iter().filter_map(|(k, x)| to_cv(x).map(|c| (k.clone(), c))).collect()).unwrap_or_default();
    let Some(ub) = v.get("colors").and_then(|c| c.get("userMessageBg")).and_then(to_cv) else {
        return false;
    };
    is_theme_json_light(&ThemeJson { name: String::new(), vars, colors: vec![("userMessageBg".into(), ub)], export: None, symbols: None })
}

/// HTML 내보내기용 해석된 색(원본 `getResolvedThemeColors`). 키는 JSON 색 키 순서.
pub fn get_resolved_theme_colors(json: &ThemeJson) -> Result<Vec<(String, String)>, String> {
    let is_light = is_theme_json_light(json);
    let resolved = resolve_theme_colors(&json.colors, &json.vars)?;
    let default_text = if is_light { "#000000" } else { "#e5e5e7" };
    Ok(resolved
        .into_iter()
        .map(|(k, v)| {
            let css = match v {
                ColorValue::Num(n) => ansi256_to_hex(n),
                ColorValue::Str(s) if s.is_empty() => default_text.to_string(),
                ColorValue::Str(s) => s,
            };
            (k, css)
        })
        .collect())
}

/// 내보내기 섹션의 명시 색(원본 `getThemeExportColors`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeExportColors {
    pub page_bg: Option<String>,
    pub card_bg: Option<String>,
    pub info_bg: Option<String>,
}

pub fn get_theme_export_colors(json: &ThemeJson) -> ThemeExportColors {
    let Some(ex) = &json.export else {
        return ThemeExportColors::default();
    };
    let resolve = |value: &Option<ColorValue>| -> Option<String> {
        let value = value.as_ref()?;
        match value {
            ColorValue::Num(n) => Some(ansi256_to_hex(*n)),
            ColorValue::Str(s) => {
                if s.is_empty() || s.starts_with('#') {
                    return Some(s.clone());
                }
                let var_name = s.strip_prefix('$').unwrap_or(s);
                if json.vars.iter().any(|(k, _)| k == var_name) {
                    return match resolve_var_refs(&ColorValue::Str(var_name.to_string()), &json.vars, &mut Vec::new()) {
                        Ok(ColorValue::Num(n)) => Some(ansi256_to_hex(n)),
                        Ok(ColorValue::Str(r)) => Some(r),
                        Err(_) => None,
                    };
                }
                Some(s.clone())
            }
        }
    };
    // 어느 한 색이라도 해석에서 던지면 원본은 전체를 `{}`로 돌려준다.
    let failed = [&ex.page_bg, &ex.card_bg, &ex.info_bg].iter().any(|v| {
        matches!(v, Some(ColorValue::Str(s)) if !s.is_empty() && !s.starts_with('#') && {
            let vn = s.strip_prefix('$').unwrap_or(s);
            json.vars.iter().any(|(k, _)| k == vn) && resolve_var_refs(&ColorValue::Str(vn.to_string()), &json.vars, &mut Vec::new()).is_err()
        })
    });
    if failed {
        return ThemeExportColors::default();
    }
    ThemeExportColors { page_bg: resolve(&ex.page_bg), card_bg: resolve(&ex.card_bg), info_bg: resolve(&ex.info_bg) }
}

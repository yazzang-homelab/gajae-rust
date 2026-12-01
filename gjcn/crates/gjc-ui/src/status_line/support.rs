//! 세그먼트가 기대는 작은 도구: 경로 비교(`@gajae-code/utils` dirs), 세션 강조색, MiniMax 생각 방식, 생각 수준 라벨.

use std::path::{Component, Path, PathBuf};
use url::Url;

use super::types::ModelInfo;
use crate::color::{ColorMode, color_to_ansi};
use crate::js::js_round;

// ── 경로 ──

/// `path.resolve`: 절대 경로로 만들고 `.`·`..`·중복 `/`를 정리한다(심볼릭 링크는 건드리지 않는다).
fn resolve_lexical(input: &str) -> PathBuf {
    let base = if input.starts_with('/') { PathBuf::from("/") } else { std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")) };
    let mut out = base;
    for c in Path::new(input).components() {
        match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

/// 원본 `resolveEquivalentPath`: 실제 경로가 있으면 realpath, 없으면 정리한 경로.
fn resolve_equivalent(input: &str) -> PathBuf {
    let resolved = resolve_lexical(input);
    std::fs::canonicalize(&resolved).unwrap_or(resolved)
}

fn components(p: &Path) -> Vec<String> {
    p.components().filter_map(|c| if let Component::Normal(n) = c { Some(n.to_string_lossy().to_string()) } else { None }).collect()
}

/// `path.relative(root, candidate)`가 루트 밖으로 나가지 않으면 나머지 경로(같으면 빈 문자열).
fn relative_within(root: &str, candidate: &str) -> Option<String> {
    let r = components(&resolve_equivalent(root));
    let c = components(&resolve_equivalent(candidate));
    if c.len() >= r.len() && c[..r.len()] == r[..] { Some(c[r.len()..].join("/")) } else { None }
}

/// 원본 `pathIsWithin`.
pub fn path_is_within(root: &str, candidate: &str) -> bool {
    relative_within(root, candidate).is_some()
}

/// 원본 `relativePathWithinRoot`: 안에 있고 같은 경로가 아닐 때만 상대 경로.
pub fn relative_path_within_root(root: &str, candidate: &str) -> Option<String> {
    relative_within(root, candidate).filter(|r| !r.is_empty())
}

/// `path.join(a, b)`(정리 포함).
pub fn path_join(a: &str, b: &str) -> String {
    let joined = if a.is_empty() { b.to_string() } else { format!("{a}/{b}") };
    let abs = joined.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let body = parts.join("/");
    if abs { format!("/{body}") } else if body.is_empty() { ".".to_string() } else { body }
}

/// 원본 `shortenPath`: 홈 아래 경로는 `~`로 줄인다(경계 문자가 있을 때만).
pub fn shorten_path(file_path: &str, home: &str) -> String {
    if home.is_empty() {
        return file_path.to_string();
    }
    let boundary = if home.ends_with('/') { home.to_string() } else { format!("{home}/") };
    if file_path == home || file_path.starts_with(&boundary) { format!("~{}", &file_path[home.len()..]) } else { file_path.to_string() }
}

// ── 세션 강조색(원본 `utils/session-color.ts`) ──

fn name_to_hue(name: &str) -> f64 {
    let mut hash: u32 = 5381;
    for unit in name.encode_utf16() {
        // ((hash << 5) + hash) ^ unit : `<<`는 32비트 정수, `+`는 배정밀도 수, `^`는 다시 32비트 정수로 접힌다.
        let shifted = (hash as i32).wrapping_shl(5) as i64;
        let sum = shifted + hash as i64;
        let as_i32 = sum as i32; // ToInt32: 2^32 법
        hash = (as_i32 ^ unit as i32) as u32;
    }
    (hash % 360) as f64
}

fn hsl_to_hex(h: f64, s: f64, l: f64) -> String {
    let a = s * l.min(1.0 - l);
    let f = |n: f64| -> String {
        let k = (n + h / 30.0) % 12.0;
        // `clamp`은 NaN을 그대로 돌려주지만 `min`/`max` 사슬은 NaN을 버리므로(JS `Math.min/max`와 다름) 사슬을 유지한다.
        #[allow(clippy::manual_clamp)]
        let color = l - a * (k - 3.0).min(9.0 - k).min(1.0).max(-1.0);
        format!("{:02x}", js_round(255.0 * color) as i64)
    };
    format!("#{}{}{}", f(0.0), f(8.0), f(4.0))
}

/// 원본 `getSessionAccentHex`.
pub fn get_session_accent_hex(name: &str) -> String {
    hsl_to_hex(name_to_hue(name), 0.9, 0.72)
}

/// 원본 `getSessionAccentAnsi`(트루컬러 전경색).
pub fn get_session_accent_ansi(hex: &str) -> Option<String> {
    if hex.is_empty() {
        return None;
    }
    color_to_ansi(hex, ColorMode::Truecolor).ok()
}

// ── 생각 방식 ──

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MiniMaxMode {
    Toggle,
    AlwaysOn,
}

/// 원본 `getMiniMaxThinkingMode`(해석된 기본 주소 인자는 쓰지 않는다).
pub fn get_mini_max_thinking_mode(model: &ModelInfo) -> Option<MiniMaxMode> {
    let direct = (model.api == "anthropic-messages" && (model.provider == "minimax" || model.provider == "minimax-cn"))
        || (model.api == "openai-completions" && (model.provider == "minimax-code" || model.provider == "minimax-code-cn"));
    if !direct {
        return None;
    }
    let endpoint = Url::parse(&model.base_url).ok()?;
    let host = if model.provider.ends_with("-cn") { "api.minimaxi.com" } else { "api.minimax.io" };
    let path = endpoint.path().trim_end_matches('/');
    let valid_path = if model.api == "anthropic-messages" { path == "/anthropic" || path == "/anthropic/v1" } else { path == "/v1" };
    if endpoint.origin().ascii_serialization() != format!("https://{host}")
        || !valid_path
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some_and(|q| !q.is_empty())
        || endpoint.fragment().is_some_and(|f| !f.is_empty())
    {
        return None;
    }
    let id = model.id.as_deref().unwrap_or("");
    if id == "MiniMax-M3" || id == "MiniMax-M3[1m]" {
        return Some(MiniMaxMode::Toggle);
    }
    // /^MiniMax-M2(?:[.\-[]|$)/
    if let Some(rest) = id.strip_prefix("MiniMax-M2")
        && (rest.is_empty() || rest.starts_with(['.', '-', '[']))
    {
        return Some(MiniMaxMode::AlwaysOn);
    }
    None
}

/// 원본 `getThinkingLevelMetadata(level, model).label`. 모르는 수준은 원본에서 `undefined.label`로 던지므로 `None`.
pub fn thinking_level_label(level: &str, model: Option<&ModelInfo>) -> Option<&'static str> {
    match model.and_then(get_mini_max_thinking_mode) {
        Some(MiniMaxMode::AlwaysOn) => return Some("always on"),
        Some(MiniMaxMode::Toggle) if level != "inherit" => return Some(if level == "off" { "off" } else { "on" }),
        _ => {}
    }
    Some(match level {
        "inherit" => "inherit",
        "off" => "off",
        "minimal" => "min",
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" => "xhigh",
        "max" => "max",
        _ => return None,
    })
}

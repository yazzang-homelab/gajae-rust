//! 키 안내 문구(원본 `components/keybinding-hints.ts`): 키는 dim, 설명은 muted.
//! 앱 단위 키 관리자(`KeybindingsManager`)는 이 층에 없으므로 `app_*`는 이미 구한 키 목록을 받는다.

use gjc_tui::keybindings::with_keybindings;

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// `["ctrl+c", "escape"]` → `"ctrl+c/escape"`.
pub fn format_keys(keys: &[String]) -> String {
    keys.join("/")
}

/// 편집기 동작의 표시 문자열(전역 키맵에서 찾는다).
pub fn editor_key(action: &str) -> String {
    format_keys(&with_keybindings(|kb| kb.get_keys(action)))
}

/// 앱 동작의 표시 문자열(`keys`는 앱 키맵에서 구한 목록).
pub fn app_key(keys: &[String]) -> String {
    format_keys(keys)
}

fn hint(key: &str, description: &str) -> String {
    let t = theme();
    format!("{}{}", t.fg(ThemeColor::Dim, key), t.fg(ThemeColor::Muted, &format!(" {description}")))
}

pub fn key_hint(action: &str, description: &str) -> String {
    hint(&editor_key(action), description)
}

pub fn app_key_hint(keys: &[String], description: &str) -> String {
    hint(&app_key(keys), description)
}

pub fn raw_key_hint(key: &str, description: &str) -> String {
    hint(key, description)
}

/// 키 표시 문맥(원본 `KeyDisplayContext`): 플랫폼이 `darwin`이면 기호 표기.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyDisplayContext {
    pub darwin: bool,
}

impl KeyDisplayContext {
    /// 원본 `runtimeKeyDisplayContext`(`process.platform`).
    pub fn runtime() -> Self {
        Self { darwin: crate::app_keybindings::platform() == "darwin" }
    }
}

/// 원본 `formatKeyHint`(config/keybindings.ts:827): 키 ID를 사람이 읽는 표기로.
pub fn format_key_hint(key: &str, context: KeyDisplayContext) -> String {
    use gjc_tui::key_input::{KeyModifier, parse_key_id};
    let Some(parsed) = parse_key_id(key) else { return "Invalid keybinding".to_string() };
    let darwin = context.darwin;
    let modifier_label = |m: KeyModifier| match (m, darwin) {
        (KeyModifier::Ctrl, false) => "Ctrl",
        (KeyModifier::Alt, false) => "Alt",
        (KeyModifier::Shift, false) => "Shift",
        (KeyModifier::Super, false) => "Super",
        (KeyModifier::Ctrl, true) => "⌃",
        (KeyModifier::Alt, true) => "⌥",
        (KeyModifier::Shift, true) => "⇧",
        (KeyModifier::Super, true) => "⌘",
    };
    let mut parts: Vec<String> = [KeyModifier::Ctrl, KeyModifier::Alt, KeyModifier::Shift, KeyModifier::Super].into_iter().filter(|m| parsed.modifiers.contains(m)).map(|m| modifier_label(m).to_string()).collect();
    parts.push(format_base_key(&parsed.base_key, darwin));
    parts.join(if darwin { "" } else { "+" })
}

/// 원본 `formatKeyHints`: 키마다 `formatKeyHint`한 것을 `/`로 잇는다.
pub fn format_key_hints(keys: &[String], context: KeyDisplayContext) -> String {
    keys.iter().map(|k| format_key_hint(k, context)).collect::<Vec<_>>().join("/")
}

/// 원본 `KeybindingsManager.getDisplayString`: 전역 관리자에서 동작의 키를 구해 표시 문자열로(키가 없으면 빈 글).
pub fn display_string(action: &str, context: KeyDisplayContext) -> String {
    format_key_hints(&with_keybindings(|kb| kb.get_keys(action)), context)
}

fn format_base_key(base: &str, darwin: bool) -> String {
    let textual = match base {
        "esc" | "escape" => Some("Esc"),
        "enter" | "return" => Some("Enter"),
        "space" => Some("Space"),
        "tab" => Some("Tab"),
        "backspace" => Some("Backspace"),
        "delete" => Some("Delete"),
        "insert" => Some("Insert"),
        "clear" => Some("Clear"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pageUp" => Some("PgUp"),
        "pageDown" => Some("PgDn"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        _ => None,
    };
    let label = if darwin {
        match base {
            "esc" | "escape" => Some("⎋"),
            "enter" | "return" => Some("↩"),
            "tab" => Some("⇥"),
            "backspace" => Some("⌫"),
            "delete" => Some("⌦"),
            "up" => Some("↑"),
            "down" => Some("↓"),
            "left" => Some("←"),
            "right" => Some("→"),
            _ => textual,
        }
    } else {
        textual
    };
    if let Some(l) = label {
        return l.to_string();
    }
    let mut chars = base.chars();
    if base.encode_utf16().count() == 1 {
        return base.to_uppercase();
    }
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

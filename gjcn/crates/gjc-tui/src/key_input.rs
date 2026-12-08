//! 키 해석의 JS 쪽 층(원본 `packages/tui/src/keys.ts`): 키 ID 파싱, 전역 kitty 상태,
//! 원시 백스페이스·두벌식 보정, 출력 가능 글자 해석. 본체 매처는 `crate::keys`다.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::keys::{self, KeyEventType, ParsedKittyResult};

pub use crate::keys::is_bare_line_feed;

const KITTY_MOD_SHIFT: u32 = 1;
const KITTY_MOD_ALT: u32 = 2;
const KITTY_MOD_CTRL: u32 = 4;
const KITTY_MOD_SUPER: u32 = 8;
const KITTY_MOD_NUM_LOCK: u32 = 128;
const KITTY_LOCK_MASK: u32 = 64 + 128;
const RAW_BACKSPACE_CTRL_MODIFIER: u32 = 4;

static KITTY_PROTOCOL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 전역 kitty 키보드 프로토콜 상태를 정한다(터미널이 지원을 확인한 뒤 부른다).
pub fn set_kitty_protocol_active(active: bool) {
    KITTY_PROTOCOL_ACTIVE.store(active, Ordering::Relaxed);
}

pub fn is_kitty_protocol_active() -> bool {
    KITTY_PROTOCOL_ACTIVE.load(Ordering::Relaxed)
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

pub fn is_windows_terminal_session() -> bool {
    env_set("WT_SESSION") && !env_set("SSH_CONNECTION") && !env_set("SSH_CLIENT") && !env_set("SSH_TTY")
}

/// 모호한 원시 백스페이스 바이트를 칩이 기대하는 수식어에 맞춰 푼다. 둘 다 아니면 `None`.
pub fn matches_raw_backspace(data: &str, expected_modifier: u32) -> Option<bool> {
    matches_raw_backspace_with(data, expected_modifier, is_windows_terminal_session())
}

fn matches_raw_backspace_with(data: &str, expected_modifier: u32, windows_terminal: bool) -> Option<bool> {
    if data == "\x7f" {
        return Some(expected_modifier == 0);
    }
    if data != "\x08" {
        return None;
    }
    Some(if windows_terminal { expected_modifier == RAW_BACKSPACE_CTRL_MODIFIER } else { expected_modifier == 0 })
}

const BASE_KEYS: &[&str] = &[
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "`", "-", "=", "[", "]", "\\", ";", "'", "\"", ",", ".", "/", "!", "@", "#", "$",
    "%", "^", "&", "*", "(", ")", "_", "+", "|", "~", "{", "}", ":", "<", ">", "?", "escape", "esc", "enter", "return", "tab", "space",
    "backspace", "delete", "insert", "clear", "home", "end", "pageup", "pagedown", "up", "down", "left", "right", "f1", "f2", "f3", "f4",
    "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyModifier {
    Ctrl,
    Shift,
    Alt,
    Super,
}

impl KeyModifier {
    fn name(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
            Self::Alt => "alt",
            Self::Super => "super",
        }
    }
}

fn modifier_alias(s: &str) -> Option<KeyModifier> {
    Some(match s {
        "ctrl" => KeyModifier::Ctrl,
        "alt" | "option" | "meta" => KeyModifier::Alt,
        "shift" => KeyModifier::Shift,
        "super" | "cmd" | "command" => KeyModifier::Super,
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedKeyId {
    pub key_id: String,
    pub modifiers: Vec<KeyModifier>,
    pub base_key: String,
}

fn has_control_chars(data: &str) -> bool {
    let bytes = data.as_bytes();
    if bytes.len() == 1 {
        let b = bytes[0];
        return b < 32 || b == 0x7f;
    }
    if data.is_ascii() {
        return bytes.iter().any(|&b| b < 32 || b == 0x7f);
    }
    data.chars().any(|c| {
        let code = c as u32;
        code < 32 || code == 0x7f || (0x80..=0x9f).contains(&code)
    })
}

fn is_js_ws(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// 대소문자 무관 키 ID를 정규 조각으로 해석한다(`plus` 별칭, `option`/`meta`→alt, `cmd`/`command`→super).
pub fn parse_key_id(value: &str) -> Option<ParsedKeyId> {
    if has_control_chars(value) || value.is_empty() {
        return None;
    }
    let lower = value.trim_matches(is_js_ws).to_lowercase();
    // `\s*\+\s*` → `+`
    let mut collapsed = String::with_capacity(lower.len());
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let mut j = i;
        while j < chars.len() && is_js_ws(chars[j]) {
            j += 1;
        }
        if j < chars.len() && chars[j] == '+' {
            let mut k = j + 1;
            while k < chars.len() && is_js_ws(chars[k]) {
                k += 1;
            }
            collapsed.push('+');
            i = k;
        } else {
            collapsed.push(chars[i]);
            i += 1;
        }
    }
    let normalized = if collapsed == "plus" {
        "+".to_string()
    } else if let Some(stripped) = collapsed.strip_suffix("+plus") {
        format!("{stripped}++")
    } else {
        collapsed
    };
    let base_key = if normalized.ends_with('+') {
        "+"
    } else {
        normalized.rsplit('+').next().unwrap_or("")
    };
    if base_key.is_empty() || !BASE_KEYS.contains(&base_key) {
        return None;
    }
    let modifier_source = &normalized[..normalized.len() - base_key.len()];
    let mut modifiers: Vec<KeyModifier> = Vec::new();
    if !modifier_source.is_empty() {
        for part in modifier_source[..modifier_source.len() - 1].split('+') {
            let m = modifier_alias(part.trim_matches(is_js_ws))?;
            if modifiers.contains(&m) {
                return None;
            }
            modifiers.push(m);
        }
    }
    let canonical = match base_key {
        "pageup" => "pageUp",
        "pagedown" => "pageDown",
        other => other,
    };
    let mut key_id = modifiers.iter().map(|m| m.name()).collect::<Vec<_>>().join("+");
    if !key_id.is_empty() {
        key_id.push('+');
    }
    key_id.push_str(canonical);
    Some(ParsedKeyId { key_id, modifiers, base_key: canonical.to_string() })
}

/// 정규형 키 ID인가.
pub fn is_key_id(value: &str) -> bool {
    parse_key_id(value).is_some_and(|p| p.key_id == value)
}

const KOREAN_DUBEOLSIK: &[(char, &str)] = &[
    ('ㄱ', "r"), ('ㄲ', "r"), ('ㄴ', "s"), ('ㄷ', "e"), ('ㄸ', "e"), ('ㄹ', "f"), ('ㅁ', "a"), ('ㅂ', "q"), ('ㅃ', "q"), ('ㅅ', "t"),
    ('ㅆ', "t"), ('ㅇ', "d"), ('ㅈ', "w"), ('ㅉ', "w"), ('ㅊ', "c"), ('ㅋ', "z"), ('ㅌ', "x"), ('ㅍ', "v"), ('ㅎ', "g"), ('ㅏ', "k"),
    ('ㅐ', "o"), ('ㅑ', "i"), ('ㅒ', "o"), ('ㅓ', "j"), ('ㅔ', "p"), ('ㅕ', "u"), ('ㅖ', "p"), ('ㅗ', "h"), ('ㅛ', "y"), ('ㅜ', "n"),
    ('ㅠ', "b"), ('ㅡ', "m"), ('ㅣ', "l"),
];

const SINGLE_BYTE_ASCII_PRINTABLE: [&str; 94] = [
    "!", "\"", "#", "$", "%", "&", "'", "(", ")", "*", "+", ",", "-", ".", "/", "0", "1", "2", "3",
    "4", "5", "6", "7", "8", "9", ":", ";", "<", "=", ">", "?", "@", "A", "B", "C", "D", "E", "F",
    "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y",
    "Z", "[", "\\", "]", "^", "_", "`", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l",
    "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z", "{", "|", "}", "~",
];

const CTRL_LETTERS: [&str; 26] = [
    "ctrl+a", "ctrl+b", "ctrl+c", "ctrl+d", "ctrl+e", "ctrl+f", "ctrl+g", "ctrl+h", "ctrl+i",
    "ctrl+j", "ctrl+k", "ctrl+l", "ctrl+m", "ctrl+n", "ctrl+o", "ctrl+p", "ctrl+q", "ctrl+r",
    "ctrl+s", "ctrl+t", "ctrl+u", "ctrl+v", "ctrl+w", "ctrl+x", "ctrl+y", "ctrl+z",
];

pub(crate) const SHIFTED_ASCII_LETTERS: [&str; 26] = [
    "shift+a", "shift+b", "shift+c", "shift+d", "shift+e", "shift+f", "shift+g", "shift+h",
    "shift+i", "shift+j", "shift+k", "shift+l", "shift+m", "shift+n", "shift+o", "shift+p",
    "shift+q", "shift+r", "shift+s", "shift+t", "shift+u", "shift+v", "shift+w", "shift+x",
    "shift+y", "shift+z",
];

#[inline]
fn single_byte_parse_key(code: u8) -> Option<&'static str> {
    match code {
        0x1b => Some("escape"),
        0x09 => Some("tab"),
        0x0d | 0x0a => Some("enter"),
        0x00 => Some("ctrl+space"),
        0x20 => Some("space"),
        0x7f | 0x08 => Some("backspace"),
        28 => Some("ctrl+\\"),
        29 => Some("ctrl+]"),
        30 => Some("ctrl+^"),
        31 => Some("ctrl+_"),
        1..=26 => Some(CTRL_LETTERS[(code - 1) as usize]),
        33..=126 => Some(SINGLE_BYTE_ASCII_PRINTABLE[(code - 33) as usize]),
        _ => None,
    }
}

#[inline]
fn single_byte_canonical_match_key(code: u8) -> Option<&'static str> {
    if code.is_ascii_uppercase() {
        return Some(SHIFTED_ASCII_LETTERS[(code - b'A') as usize]);
    }
    single_byte_parse_key(code)
}

fn format_with_modifiers(modifier: u32, key_name: &str) -> String {
    if modifier == 0 {
        return key_name.to_string();
    }
    let has_alt = (modifier & KITTY_MOD_ALT) != 0;
    let has_shift = (modifier & KITTY_MOD_SHIFT) != 0;
    let mut result = String::with_capacity(key_name.len() + 16);
    if has_alt && has_shift {
        result.push_str("alt+shift+");
    } else if has_shift {
        result.push_str("shift+");
    }
    if (modifier & KITTY_MOD_CTRL) != 0 {
        result.push_str("ctrl+");
    }
    if has_alt && !has_shift {
        result.push_str("alt+");
    }
    if (modifier & KITTY_MOD_SUPER) != 0 {
        result.push_str("super+");
    }
    result.push_str(key_name);
    result
}

fn normalize_canonical_base_key(raw_key: &str) -> Option<&'static str> {
    let bytes = raw_key.as_bytes();
    if bytes.len() == 1 {
        let code = bytes[0];
        if !(0x21..=0x7e).contains(&code) {
            return None;
        }
        let lower = code.to_ascii_lowercase();
        return Some(SINGLE_BYTE_ASCII_PRINTABLE[(lower - 33) as usize]);
    }
    if !raw_key.is_ascii() {
        return None;
    }
    if raw_key.eq_ignore_ascii_case("plus") {
        return Some("+");
    }
    if raw_key.eq_ignore_ascii_case("esc") || raw_key.eq_ignore_ascii_case("escape") {
        return Some("escape");
    }
    if raw_key.eq_ignore_ascii_case("return") || raw_key.eq_ignore_ascii_case("enter") {
        return Some("enter");
    }
    if raw_key.eq_ignore_ascii_case("pageup") {
        return Some("pageUp");
    }
    if raw_key.eq_ignore_ascii_case("pagedown") {
        return Some("pageDown");
    }
    const NAMED: &[&str] = &[
        "space", "tab", "backspace", "insert", "delete", "clear", "home", "end",
        "up", "down", "left", "right", "f1", "f2", "f3", "f4", "f5", "f6",
        "f7", "f8", "f9", "f10", "f11", "f12",
    ];
    NAMED.iter().copied().find(|&name| raw_key.eq_ignore_ascii_case(name))
}

/// Normalize a key identifier into the canonical `parse_key()` output format.
/// Returns `None` for invalid key IDs.
pub fn canonicalize_key_id(key_id: &str) -> Option<String> {
    let s = key_id.trim();
    if s.is_empty() {
        return None;
    }
    let (prefix, forced_key_plus): (&str, bool) = if s == "+" {
        ("", true)
    } else if let Some(stripped) = s.strip_suffix("++") {
        if stripped.is_empty() || stripped.ends_with('+') {
            return None;
        }
        (stripped, true)
    } else {
        (s, false)
    };

    let mut modifier: u32 = 0;
    let mut key: Option<&str> = if forced_key_plus { Some("+") } else { None };
    let part_count = prefix.split('+').count();

    for (i, raw_part) in prefix.split('+').enumerate() {
        let part = raw_part.trim();
        if part.is_empty() {
            if forced_key_plus && i + 1 == part_count {
                continue;
            }
            return None;
        }
        if part.eq_ignore_ascii_case("ctrl") {
            if (!forced_key_plus && key.is_some()) || (modifier & KITTY_MOD_CTRL) != 0 {
                return None;
            }
            modifier |= KITTY_MOD_CTRL;
        } else if part.eq_ignore_ascii_case("shift") {
            if (!forced_key_plus && key.is_some()) || (modifier & KITTY_MOD_SHIFT) != 0 {
                return None;
            }
            modifier |= KITTY_MOD_SHIFT;
        } else if part.eq_ignore_ascii_case("alt")
            || part.eq_ignore_ascii_case("option")
            || part.eq_ignore_ascii_case("meta")
        {
            if (!forced_key_plus && key.is_some()) || (modifier & KITTY_MOD_ALT) != 0 {
                return None;
            }
            modifier |= KITTY_MOD_ALT;
        } else if part.eq_ignore_ascii_case("command")
            || part.eq_ignore_ascii_case("cmd")
            || part.eq_ignore_ascii_case("super")
        {
            if (!forced_key_plus && key.is_some()) || (modifier & KITTY_MOD_SUPER) != 0 {
                return None;
            }
            modifier |= KITTY_MOD_SUPER;
        } else {
            if key.is_some() {
                return None;
            }
            key = Some(part);
        }
    }

    let canonical_base = normalize_canonical_base_key(key?)?;
    Some(format_with_modifiers(modifier, canonical_base))
}

#[inline]
fn is_escape_edge_case_requiring_native_match(data: &str) -> bool {
    let b = data.as_bytes();
    if b.len() < 2 {
        return false;
    }
    // Unwrapped double-ESC (e.g. "\x1b\x1b" or "\x1b\x1ba") differs between parse_key and matches_key.
    if b[1] == 0x1b && (b.len() < 3 || (b[2] != b'[' && b[2] != b'O')) {
        return true;
    }
    // Kitty CSI-u with an explicit ;text third field or :shifted/:base_layout key subfields
    // can differ between parse_key (single canonical result) and matches_key (multi-candidate match).
    if b.len() >= 5 && b[1] == b'[' && b[b.len() - 1] == b'u' {
        let key_end = match b[2..].iter().position(|&c| c == b';') {
            Some(first_semi) => {
                if b[2 + first_semi + 1..].contains(&b';') {
                    return true;
                }
                2 + first_semi
            }
            None => b.len() - 1,
        };
        if b[2..key_end].contains(&b':') {
            return true;
        }
    }
    false
}

#[inline]
fn korean_dubeolsik_base_key(codepoint: u32) -> Option<&'static str> {
    if !(0x3131..=0x3163).contains(&codepoint) {
        return None;
    }
    let ch = char::from_u32(codepoint)?;
    KOREAN_DUBEOLSIK.iter().find(|&&(c, _)| c == ch).map(|&(_, base)| base)
}

/// Leading CSI-u codepoint prefix check (fast reject for non-Hangul inputs) + Korean Dubeolsik resolution.
fn resolve_korean_dubeolsik_kitty_key(data: &str) -> Option<String> {
    let b = data.as_bytes();
    if b.len() < 4 || b[0] != 0x1b || b[1] != b'[' || b[b.len() - 1] != b'u' {
        return None;
    }
    // Fast leading `^\x1b\[(\d+)[:;u]` scan.
    let mut i = 2usize;
    let mut cp: u32 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        cp = cp.checked_mul(10)?.checked_add(u32::from(b[i] - b'0'))?;
        i += 1;
    }
    if i == 2 || i >= b.len() || !matches!(b[i], b':' | b';' | b'u') {
        return None;
    }
    let base_key = korean_dubeolsik_base_key(cp)?;

    let event = keys::parse_kitty_sequence(data)?;
    if event.event_type == Some(KeyEventType::Release) || event.base_layout_key.is_some() {
        return None;
    }
    let effective_mod = event.modifier & !KITTY_LOCK_MASK;
    if (effective_mod & (KITTY_MOD_ALT | KITTY_MOD_CTRL | KITTY_MOD_SUPER)) == 0 {
        return None;
    }
    if (effective_mod & !(KITTY_MOD_SHIFT | KITTY_MOD_ALT | KITTY_MOD_CTRL | KITTY_MOD_SUPER)) != 0 {
        return None;
    }
    Some(format_with_modifiers(effective_mod, base_key))
}

/// Resolved canonical key match candidates for fast keybinding dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyMatchCandidates {
    pub primary: Option<String>,
    pub secondary: Option<String>,
    pub use_fallback: bool,
}

/// Resolve input data to primary/secondary canonical key names using global kitty/WT state.
pub fn resolve_key_match_candidates(data: &str) -> KeyMatchCandidates {
    resolve_key_match_candidates_with(data, is_kitty_protocol_active(), is_windows_terminal_session())
}

/// Resolve input data to primary/secondary canonical key names with explicit state.
pub fn resolve_key_match_candidates_with(data: &str, kitty: bool, windows_terminal: bool) -> KeyMatchCandidates {
    let b = data.as_bytes();
    if b.len() == 1 {
        let code = b[0];
        if code > 0x7f {
            return KeyMatchCandidates { primary: None, secondary: None, use_fallback: false };
        }
        if code == 0x08 {
            return KeyMatchCandidates {
                primary: Some(if windows_terminal { "ctrl+backspace" } else { "backspace" }.to_string()),
                secondary: None,
                use_fallback: false,
            };
        }
        return KeyMatchCandidates {
            primary: single_byte_canonical_match_key(code).map(str::to_string),
            secondary: match code {
                0x00 => Some("ctrl+@".to_string()),
                0x1f => Some("ctrl+-".to_string()),
                _ => None,
            },
            use_fallback: false,
        };
    }
    if b.is_empty() || b[0] != 0x1b {
        return KeyMatchCandidates { primary: None, secondary: None, use_fallback: false };
    }
    if is_escape_edge_case_requiring_native_match(data) {
        return KeyMatchCandidates { primary: None, secondary: None, use_fallback: true };
    }
    if let Some(parsed) = keys::parse_key(data, kitty) {
        return KeyMatchCandidates {
            primary: Some(parsed),
            secondary: (!kitty && data == "\x1b\x1f").then(|| "ctrl+alt+-".to_string()),
            use_fallback: false,
        };
    }
    KeyMatchCandidates {
        primary: resolve_korean_dubeolsik_kitty_key(data),
        secondary: None,
        use_fallback: false,
    }
}

/// 한글 두벌식 자모 CSI-u 입력을 영문 단축키 자리로 매칭한다(kitty 비활성 때도 허용: iTerm2 CSI-u 등).
fn matches_korean_dubeolsik_kitty(data: &str, key_id: &str) -> bool {
    let Some(resolved) = resolve_korean_dubeolsik_kitty_key(data) else { return false };
    canonicalize_key_id(key_id).as_deref() == Some(resolved.as_str())
}

/// 전역 kitty 상태를 쓰는 `matchesKey`.
pub fn matches_key(data: &str, key_id: &str) -> bool {
    matches_key_with(data, key_id, is_kitty_protocol_active(), is_windows_terminal_session())
}

/// 상태를 인자로 받는 `matchesKey`(시험·터미널 층에서 명시적으로 쓴다).
pub fn matches_key_with(data: &str, key_id: &str, kitty: bool, windows_terminal: bool) -> bool {
    if data == "\x08" {
        if key_id == "ctrl+backspace" {
            return matches_raw_backspace_with(data, RAW_BACKSPACE_CTRL_MODIFIER, windows_terminal) == Some(true);
        }
        if key_id == "backspace" {
            return matches_raw_backspace_with(data, 0, windows_terminal) == Some(true);
        }
        return canonicalize_key_id(key_id).as_deref() == Some("backspace");
    }
    let b = data.as_bytes();
    if b.len() == 1 {
        let code = b[0];
        if code > 0x7f {
            return false;
        }
        let Some(canonical) = canonicalize_key_id(key_id) else { return false };
        if single_byte_canonical_match_key(code) == Some(canonical.as_str()) {
            return true;
        }
        if code == 0x00 {
            return canonical == "ctrl+@";
        }
        if code == 0x1f {
            return canonical == "ctrl+-";
        }
        return false;
    }
    if b.is_empty() || b[0] != 0x1b {
        return false;
    }
    if !is_escape_edge_case_requiring_native_match(data) {
        let Some(canonical) = canonicalize_key_id(key_id) else { return false };
        if let Some(parsed) = keys::parse_key(data, kitty) {
            if canonical == parsed {
                return true;
            }
            if !kitty && data == "\x1b\x1f" && canonical == "ctrl+alt+-" {
                return true;
            }
            return false;
        }
        return resolve_korean_dubeolsik_kitty_key(data).as_deref() == Some(canonical.as_str());
    }
    // Not gated on kitty: terminals can send CSI-u without the Kitty protocol
    // (iTerm2's "Report modifiers using CSI u"), the native matcher already accepts
    // Latin CSI-u in that mode, and a Hangul jamo codepoint is unambiguous.
    keys::matches_key(data, key_id, kitty) || matches_korean_dubeolsik_kitty(data, key_id)
}

/// 전역 kitty 상태를 쓰는 `parseKey`.
pub fn parse_key(data: &str) -> Option<String> {
    let b = data.as_bytes();
    if b.len() == 1 {
        return single_byte_parse_key(b[0]).map(str::to_string);
    }
    if b.is_empty() || b[0] != 0x1b {
        return None;
    }
    keys::parse_key(data, is_kitty_protocol_active())
}

pub fn parse_kitty_sequence(data: &str) -> Option<ParsedKittyResult> {
    keys::parse_kitty_sequence(data)
}

/// `\x1b[...:3<종결>` 꼴 키 해제 이벤트인가(`[\d:;]*` 뒤 `:3`과 종결 문자).
fn is_kitty_event(data: &str, event: u8) -> bool {
    let Some(rest) = data.strip_prefix("\x1b[") else { return false };
    let b = rest.as_bytes();
    let Some((&last, head)) = b.split_last() else { return false };
    if !b"u~ABCDEFHPQRS".contains(&last) {
        return false;
    }
    let Some((&ev, head)) = head.split_last() else { return false };
    if ev != event {
        return false;
    }
    let Some((&colon, head)) = head.split_last() else { return false };
    colon == b':' && head.iter().all(|c| c.is_ascii_digit() || *c == b':' || *c == b';')
}

pub fn is_key_release(data: &str) -> bool {
    is_key_release_with(data, is_kitty_protocol_active())
}

pub fn is_key_release_with(data: &str, kitty: bool) -> bool {
    let b = data.as_bytes();
    kitty
        && b.len() >= 6
        && b[0] == 0x1b
        && b[1] == b'['
        && b[b.len() - 3] == b':'
        && b[b.len() - 2] == b'3'
        && is_kitty_event(data, b'3')
}

pub fn is_key_repeat(data: &str) -> bool {
    is_key_repeat_with(data, is_kitty_protocol_active())
}

pub fn is_key_repeat_with(data: &str, kitty: bool) -> bool {
    let b = data.as_bytes();
    kitty
        && b.len() >= 6
        && b[0] == 0x1b
        && b[1] == b'['
        && b[b.len() - 3] == b':'
        && b[b.len() - 2] == b'2'
        && is_kitty_event(data, b'2')
}

fn is_valid_protocol_number(v: u64) -> bool {
    v <= 0xffff_ffff
}

fn is_printable_code_point(v: u64) -> bool {
    (32..=0x10ffff).contains(&v) && v != 0x7f && !(0x80..=0x9f).contains(&v) && !(0xd800..=0xdfff).contains(&v)
}

fn keypad_operator_text(cp: u64) -> Option<&'static str> {
    Some(match cp {
        57410 => "/",
        57411 => "*",
        57412 => "-",
        57413 => "+",
        57415 => "=",
        _ => return None,
    })
}

fn keypad_numpad_text(cp: u64) -> Option<&'static str> {
    Some(match cp {
        57399 => "0",
        57400 => "1",
        57401 => "2",
        57402 => "3",
        57403 => "4",
        57404 => "5",
        57405 => "6",
        57406 => "7",
        57407 => "8",
        57408 => "9",
        57409 => ".",
        _ => return None,
    })
}

/// `parseInt`처럼 십진 숫자열을 읽는다(크기 초과는 `u64::MAX`로 눌러 유효 범위 검사에서 걸러진다).
fn parse_num(s: &str) -> u64 {
    s.bytes().fold(0u64, |acc, b| acc.saturating_mul(10).saturating_add((b - b'0') as u64))
}

/// kitty CSI-u 정규식 `^\x1b\[(\d+)(?::(\d*))?(?::(\d+))?(?:;(\d+))?(?::(\d+))?(?:;([\d:]*))?u$`.
struct CsiU<'a> {
    codepoint: &'a str,
    shifted: Option<&'a str>,
    mods: Option<&'a str>,
    event: Option<&'a str>,
    text: Option<&'a str>,
}

fn digits_at(b: &[u8], mut i: usize) -> (usize, usize) {
    let s = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    (s, i)
}

fn match_csi_u(data: &str) -> Option<CsiU<'_>> {
    let rest = data.strip_prefix("\x1b[")?;
    let rest = rest.strip_suffix('u')?;
    let b = rest.as_bytes();
    let (s0, e0) = digits_at(b, 0);
    if e0 == s0 {
        return None;
    }
    let mut i = e0;
    let mut out = CsiU { codepoint: &rest[s0..e0], shifted: None, mods: None, event: None, text: None };
    // (?::(\d*))?
    let mut had_colon1 = false;
    if i < b.len() && b[i] == b':' {
        let (s, e) = digits_at(b, i + 1);
        out.shifted = Some(&rest[s..e]);
        i = e;
        had_colon1 = true;
    }
    // (?::(\d+))? — 정규식에서 두 번째 콜론 그룹(여기선 `:base_layout`)은 값이 쓰이지 않지만 문법상 소비한다.
    if i < b.len() && b[i] == b':' {
        let (s, e) = digits_at(b, i + 1);
        if e > s {
            i = e;
        } else {
            // 숫자가 없으면 이 그룹은 건너뛴다(정규식 역추적).
        }
    }
    let _ = had_colon1;
    // (?:;(\d+))?
    if i < b.len() && b[i] == b';' {
        let (s, e) = digits_at(b, i + 1);
        if e > s {
            out.mods = Some(&rest[s..e]);
            i = e;
        }
    }
    // (?::(\d+))?
    if i < b.len() && b[i] == b':' {
        let (s, e) = digits_at(b, i + 1);
        if e > s {
            out.event = Some(&rest[s..e]);
            i = e;
        }
    }
    // (?:;([\d:]*))?
    if i < b.len() && b[i] == b';' {
        let mut e = i + 1;
        while e < b.len() && (b[e].is_ascii_digit() || b[e] == b':') {
            e += 1;
        }
        out.text = Some(&rest[i + 1..e]);
        i = e;
    }
    (i == b.len()).then_some(out)
}

fn char_from(v: u64) -> Option<char> {
    u32::try_from(v).ok().and_then(char::from_u32)
}

fn decode_kitty_printable(data: &str) -> Option<String> {
    let b = data.as_bytes();
    if b.len() < 4 || b[0] != 0x1b || b[1] != b'[' || b[b.len() - 1] != b'u' {
        return None;
    }
    let m = match_csi_u(data)?;
    let codepoint = parse_num(m.codepoint);
    if !is_valid_protocol_number(codepoint) {
        return None;
    }
    let event_type = m.event.filter(|t| !t.is_empty()).map(parse_num);
    if let Some(e) = event_type
        && e != 1
        && e != 2
    {
        return None;
    }
    let shifted = m.shifted.filter(|s| !s.is_empty()).map(parse_num);
    let mod_value = match m.mods {
        Some(s) if !s.is_empty() => parse_num(s),
        _ => 1,
    };
    if !is_valid_protocol_number(mod_value) || mod_value < 1 {
        return None;
    }
    let modifier = (mod_value - 1) as u32;
    let effective = modifier & !KITTY_LOCK_MASK;
    let supported = KITTY_MOD_SHIFT | KITTY_MOD_ALT | KITTY_MOD_CTRL | KITTY_MOD_SUPER;
    if effective & !supported != 0 {
        return None;
    }
    if effective & (KITTY_MOD_ALT | KITTY_MOD_CTRL | KITTY_MOD_SUPER) != 0 {
        return None;
    }
    if let Some(text) = m.text.filter(|t| !t.is_empty()) {
        let cps: Vec<u64> = text
            .split(':')
            .filter(|p| !p.is_empty())
            .map(parse_num)
            .filter(|&v| is_printable_code_point(v))
            .collect();
        if cps.is_empty() {
            return None;
        }
        let mut s = String::new();
        for v in cps {
            s.push(char_from(v)?);
        }
        return Some(s);
    }
    if let Some(t) = keypad_operator_text(codepoint) {
        return Some(t.to_string());
    }
    if effective == 0
        && modifier & KITTY_MOD_NUM_LOCK != 0
        && let Some(t) = keypad_numpad_text(codepoint)
    {
        return Some(t.to_string());
    }
    let mut effective_cp = codepoint;
    if effective & KITTY_MOD_SHIFT != 0
        && let Some(sh) = shifted
    {
        effective_cp = sh;
    }
    if (0xe000..=0xf8ff).contains(&effective_cp) {
        return None;
    }
    if !is_printable_code_point(effective_cp) {
        return None;
    }
    char_from(effective_cp).map(String::from)
}

/// xterm `modifyOtherKeys` 꼴 `CSI 27 ; 수식어 ; 키코드 ~`를 해석한다.
fn parse_modify_other_keys(data: &str) -> Option<(u32, u64)> {
    let b = data.as_bytes();
    if b.len() < 9 || b[0] != 0x1b || b[1] != b'[' || b[2] != b'2' || b[3] != b'7' || b[4] != b';' || b[b.len() - 1] != b'~' {
        return None;
    }
    let rest = &data[5..data.len() - 1];
    let (a, b) = rest.split_once(';')?;
    if a.is_empty() || b.is_empty() || !a.bytes().all(|c| c.is_ascii_digit()) || !b.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mod_value = parse_num(a);
    let cp = parse_num(b);
    if !is_valid_protocol_number(mod_value) || mod_value < 1 || !is_valid_protocol_number(cp) {
        return None;
    }
    Some(((mod_value - 1) as u32, cp))
}

fn decode_modify_other_keys_printable(data: &str) -> Option<String> {
    let (modifier, cp) = parse_modify_other_keys(data)?;
    if (modifier & !KITTY_LOCK_MASK) & !KITTY_MOD_SHIFT != 0 {
        return None;
    }
    if !is_printable_code_point(cp) {
        return None;
    }
    char_from(cp).map(String::from)
}

/// 터미널 입력이 나타내는 출력 가능 글자(kitty CSI-u 우선, 다음 modifyOtherKeys).
pub fn decode_printable_key(data: &str) -> Option<String> {
    let b = data.as_bytes();
    if b.len() < 4 || b[0] != 0x1b {
        return None;
    }
    decode_kitty_printable(data).or_else(|| decode_modify_other_keys_printable(data))
}

/// 원시 입력에서 출력 가능 글자를 뽑는다(텍스트 입력 컴포넌트용).
pub fn extract_printable_text(data: &str) -> Option<String> {
    let b = data.as_bytes();
    if b.is_empty() {
        return None;
    }
    if b.len() == 1 {
        let code = b[0];
        if (0x20..=0x7e).contains(&code) {
            return Some(data.to_string());
        }
        return None;
    }
    if b[0] == 0x1b
        && let Some(p) = decode_printable_key(data)
        && !has_control_chars(&p)
    {
        return Some(p);
    }
    if has_control_chars(data) {
        return None;
    }
    Some(data.to_string())
}

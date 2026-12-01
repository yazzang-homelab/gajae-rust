//! 키 해석의 JS 쪽 층(원본 `packages/tui/src/keys.ts`): 키 ID 파싱, 전역 kitty 상태,
//! 원시 백스페이스·두벌식 보정, 출력 가능 글자 해석. 본체 매처는 `crate::keys`다.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::keys::{self, KeyEventType, ParsedKittyResult};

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

/// kitty 모드에서 한글 두벌식 자모 입력을 영문 단축키 자리로 매칭한다.
fn matches_korean_dubeolsik_kitty(data: &str, key_id: &str) -> bool {
    let Some(event) = keys::parse_kitty_sequence(data) else { return false };
    if event.event_type == Some(KeyEventType::Release) || event.base_layout_key.is_some() {
        return false;
    }
    let Some(ch) = u32::try_from(event.codepoint).ok().and_then(char::from_u32) else { return false };
    let Some(&(_, base)) = KOREAN_DUBEOLSIK.iter().find(|(c, _)| *c == ch) else { return false };
    let Some(expected) = parse_key_id(key_id) else { return false };
    if !expected.modifiers.iter().any(|m| matches!(m, KeyModifier::Alt | KeyModifier::Ctrl | KeyModifier::Super))
        || expected.base_key != base
    {
        return false;
    }
    let mut mask = 0;
    for m in &expected.modifiers {
        mask |= match m {
            KeyModifier::Shift => KITTY_MOD_SHIFT,
            KeyModifier::Alt => KITTY_MOD_ALT,
            KeyModifier::Ctrl => KITTY_MOD_CTRL,
            KeyModifier::Super => KITTY_MOD_SUPER,
        };
    }
    (event.modifier & !KITTY_LOCK_MASK) == mask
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
    }
    keys::matches_key(data, key_id, kitty) || (kitty && matches_korean_dubeolsik_kitty(data, key_id))
}

/// 전역 kitty 상태를 쓰는 `parseKey`.
pub fn parse_key(data: &str) -> Option<String> {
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
    kitty && !data.contains("\x1b[200~") && is_kitty_event(data, b'3')
}

pub fn is_key_repeat(data: &str) -> bool {
    is_key_repeat_with(data, is_kitty_protocol_active())
}

pub fn is_key_repeat_with(data: &str, kitty: bool) -> bool {
    kitty && !data.contains("\x1b[200~") && is_kitty_event(data, b'2')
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
    let rest = data.strip_prefix("\x1b[27;")?.strip_suffix('~')?;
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
    decode_kitty_printable(data).or_else(|| decode_modify_other_keys_printable(data))
}

/// 원시 입력에서 출력 가능 글자를 뽑는다(텍스트 입력 컴포넌트용).
pub fn extract_printable_text(data: &str) -> Option<String> {
    if let Some(p) = decode_printable_key(data)
        && !has_control_chars(&p)
    {
        return Some(p);
    }
    if data.is_empty() || has_control_chars(data) {
        return None;
    }
    Some(data.to_string())
}

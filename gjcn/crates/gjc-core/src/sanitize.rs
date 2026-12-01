//! 글에서 터미널 제어열과 제어 문자를 지운다. 원본 `sanitizeText`(`packages/utils/src/sanitize-text.ts`).
//!
//! 원본은 도구 결과의 글 블록마다 이 함수를 건다(`packages/agent/src/agent-loop.ts:1143`, `coerceToolResult`).
//! 그래서 모델이 받는 도구 결과에는 CR·ESC 같은 제어 문자가 없다.
//!
//! 규칙(원본 식 그대로):
//! 1. C0 제어 문자(`\t`·`\n` 제외), DEL, C1 제어 문자가 하나도 없으면 글을 그대로 돌려준다.
//! 2. ESC가 있으면 터미널 제어열을 먼저 지운다(원본 `Bun.stripANSI`).
//! 3. 남은 제어 문자를 지운다.
//!
//! 제어열 해석은 `Bun.stripANSI`를 표본 6022개로 맞췄다(`tests/sanitize_fixture.rs`,
//! 픽스처는 `parity/sanitize_fixture.gen.ts`가 만든다).
//!
//! # 원본과 다른 점
//! - 원본은 짝 없는 대리 문자(lone surrogate)를 먼저 지운다. Rust `str`에는 그런 값이 없어 그 단계가 없다.
//! - `Bun.stripANSI`는 UTF-16 단위로 지운다. `ESC`·중간 바이트 뒤에 BMP 밖 글자(이모지 등)가 오면 원본은
//!   대리 문자 쌍의 앞쪽만 삼켜 짝 없는 뒤쪽을 남긴다. 여기서는 그 글자를 통째로 삼킨다.

/// 지워야 하는 제어 문자인가. 원본 `CONTROL_RE = /[\x00-\x08\x0B-\x1F\x7F-\x9F]/`.
fn is_control(c: char) -> bool {
    matches!(c, '\u{00}'..='\u{08}' | '\u{0b}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// 터미널 제어열과 제어 문자를 지운다(개행·탭은 남긴다).
pub fn sanitize_text(text: &str) -> String {
    if !text.chars().any(is_control) {
        return text.to_string();
    }
    let stripped = if text.contains('\u{1b}') { strip_ansi(text) } else { text.to_string() };
    stripped.chars().filter(|c| !is_control(*c)).collect()
}

/// 제어열 해석 상태. `Bun.stripANSI`를 표본으로 맞춘 것이다.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    /// ESC 바로 뒤.
    Escape,
    /// ESC와 중간 바이트(`0x20..=0x2f`) 하나 뒤. 다음 글자 하나까지가 제어열이다.
    EscapeIntermediate,
    /// CSI(`ESC [`, C1 `0x9b`) 안. 끝 바이트(`0x40..=0x7e`)가 나올 때까지 삼킨다.
    Csi,
    /// OSC(`ESC ]`, C1 `0x9d`) 안. BEL이나 ST로 끝난다.
    Osc,
    /// DCS·SOS·PM·APC(`ESC P`·`X`·`^`·`_`, C1 `0x90`·`0x98`·`0x9e`·`0x9f`) 안. ST로만 끝난다.
    Str,
}

/// 터미널 제어열을 지운다. 원본 `Bun.stripANSI`.
///
/// - 제어열 안에서 ESC를 만나면 그 제어열은 버리고 새 제어열을 시작한다(`ESC \`가 ST 노릇을 하는 것도 이 규칙이다).
/// - CAN(`0x18`)·SUB(`0x1a`)는 제어열을 끊고 자신도 사라진다. CSI·ESC 뒤의 ST(`0x9c`)도 그렇다.
/// - 끝나지 않은 제어열은 글 끝까지 삼킨다.
/// - C1 시작 문자(`0x9b` 등)는 제어열 밖에서만 제어열을 연다.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut state = State::Ground;
    for c in text.chars() {
        state = match state {
            State::Ground => match c {
                '\u{1b}' => State::Escape,
                '\u{9b}' => State::Csi,
                '\u{9d}' => State::Osc,
                '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => State::Str,
                _ => {
                    out.push(c);
                    State::Ground
                }
            },
            State::Escape => match c {
                '\u{1b}' => State::Escape,
                '\u{18}' | '\u{1a}' | '\u{9c}' => State::Ground,
                '[' | '\u{9b}' => State::Csi,
                ']' | '\u{9d}' => State::Osc,
                'P' | 'X' | '^' | '_' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => State::Str,
                '\u{20}'..='\u{2f}' => State::EscapeIntermediate,
                '\u{30}'..='\u{7e}' => State::Ground,
                // 제어열이 아니다. ESC만 사라지고 이 글자는 남는다.
                _ => {
                    out.push(c);
                    State::Ground
                }
            },
            State::EscapeIntermediate => {
                if c == '\u{1b}' {
                    State::Escape
                } else {
                    State::Ground
                }
            }
            State::Csi => match c {
                '\u{1b}' => State::Escape,
                '\u{18}' | '\u{1a}' | '\u{9c}' | '\u{40}'..='\u{7e}' => State::Ground,
                _ => State::Csi,
            },
            State::Osc => match c {
                '\u{1b}' => State::Escape,
                '\u{07}' | '\u{18}' | '\u{1a}' | '\u{9c}' => State::Ground,
                _ => State::Osc,
            },
            State::Str => match c {
                '\u{1b}' => State::Escape,
                '\u{18}' | '\u{1a}' | '\u{9c}' => State::Ground,
                _ => State::Str,
            },
        };
    }
    out
}

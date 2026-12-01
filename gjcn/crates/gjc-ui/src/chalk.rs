//! `chalk` 5의 수식어 스타일(bold·italic·underline·strikethrough·inverse) 적용.
//! 원본은 `chalk.level`이 0이면(색을 못 쓰는 터미널·`NO_COLOR`) 글을 그대로 돌려준다.
//! 여기서는 `set_enabled`로 같은 분기를 선택한다(기본은 켜짐 = 일반 TTY의 level ≥ 1).

use std::cell::Cell;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(true) };
}

/// 수식어 출력 여부(`chalk.level > 0`).
pub fn set_enabled(enabled: bool) {
    ENABLED.with(|e| e.set(enabled));
}

pub fn enabled() -> bool {
    ENABLED.with(|e| e.get())
}

fn replace_all_reopen(s: &str, close: &str, open: &str) -> String {
    // 원본 stringReplaceAll(string, close, close + open)
    s.replace(close, &format!("{close}{open}"))
}

/// 첫 `\n`부터 모든 줄바꿈 앞뒤에서 스타일을 닫고 다시 연다(원본 `stringEncaseCRLFWithFirstIndex`).
fn encase_crlf(s: &str, close: &str, open: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut end = 0usize;
    let bytes = s.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = s[search_from..].find('\n') {
        let index = search_from + rel;
        let got_cr = index > 0 && bytes[index - 1] == b'\r';
        let upto = if got_cr { index - 1 } else { index };
        out.push_str(&s[end..upto]);
        out.push_str(close);
        out.push_str(if got_cr { "\r\n" } else { "\n" });
        out.push_str(open);
        end = index + 1;
        search_from = end;
    }
    out.push_str(&s[end..]);
    out
}

fn apply(open: &str, close: &str, text: &str) -> String {
    if !enabled() || text.is_empty() {
        return text.to_string();
    }
    let mut s = text.to_string();
    if s.contains('\u{1b}') {
        s = replace_all_reopen(&s, close, open);
    }
    if s.contains('\n') {
        s = encase_crlf(&s, close, open);
    }
    format!("{open}{s}{close}")
}

pub fn bold(text: &str) -> String {
    apply("\x1b[1m", "\x1b[22m", text)
}
pub fn italic(text: &str) -> String {
    apply("\x1b[3m", "\x1b[23m", text)
}
pub fn underline(text: &str) -> String {
    apply("\x1b[4m", "\x1b[24m", text)
}
pub fn strikethrough(text: &str) -> String {
    apply("\x1b[9m", "\x1b[29m", text)
}
pub fn inverse(text: &str) -> String {
    apply("\x1b[7m", "\x1b[27m", text)
}

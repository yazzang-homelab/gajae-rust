//! `chalk`의 기본 16색 꾸밈. 색을 쓰는 조건은 `main.rs`의 `red()`와 같다: `FORCE_COLOR`(0/false 제외)가 있으면 항상,
//! 없으면 표준 출력이 터미널이고 `NO_COLOR`가 없고 `TERM`이 dumb이 아닐 때.

use std::io::IsTerminal;

pub fn enabled() -> bool {
    let forced = std::env::var("FORCE_COLOR").ok().filter(|v| v != "0" && v != "false");
    let auto = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").as_deref() != Ok("dumb");
    forced.is_some() || (std::env::var_os("FORCE_COLOR").is_none() && auto)
}

/// chalk처럼: 빈 문자열은 그대로 두고, 줄바꿈마다 닫았다가 다시 연다.
fn wrap(open: &str, close: &str, text: &str) -> String {
    if !enabled() || text.is_empty() {
        return text.to_string();
    }
    let (o, c) = (format!("\x1b[{open}m"), format!("\x1b[{close}m"));
    let mut body = String::new();
    for ch in text.chars() {
        if ch == '\n' {
            let cr = body.ends_with('\r');
            if cr {
                body.pop();
            }
            body.push_str(&c);
            if cr {
                body.push('\r');
            }
            body.push('\n');
            body.push_str(&o);
        } else {
            body.push(ch);
        }
    }
    format!("{o}{body}{c}")
}

pub fn red(t: &str) -> String {
    wrap("31", "39", t)
}
pub fn green(t: &str) -> String {
    wrap("32", "39", t)
}
pub fn yellow(t: &str) -> String {
    wrap("33", "39", t)
}
pub fn cyan(t: &str) -> String {
    wrap("36", "39", t)
}
pub fn white(t: &str) -> String {
    wrap("37", "39", t)
}
pub fn dim(t: &str) -> String {
    wrap("2", "22", t)
}
pub fn bold(t: &str) -> String {
    wrap("1", "22", t)
}
/// `chalk.bold.blue`: 안쪽부터 `blue`, 바깥이 `bold`가 아니라 chalk는 `bold` 열기 뒤에 `blue` 열기를 둔다.
pub fn bold_blue(t: &str) -> String {
    if !enabled() || t.is_empty() {
        return t.to_string();
    }
    format!("\x1b[1m\x1b[34m{t}\x1b[39m\x1b[22m")
}

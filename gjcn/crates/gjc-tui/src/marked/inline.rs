//! 인라인 렉서(원본 `Lexer.inlineTokens`)와 인라인 토크나이저.

use super::block::{Lexer, replace_all};
use super::helpers::*;
use super::re::{Re, WS, g, g0, gs};
use super::rules::rules;
use super::{Token, tokvec, Ty};
use std::sync::OnceLock;

/// 앱이 쓰는 엄격한 취소선(`StrictStrikethroughTokenizer`): `~~` 만, 안쪽 양끝은 공백·`~`이 아니어야 한다.
fn strict_del_re() -> &'static Re {
    static R: OnceLock<Re> = OnceLock::new();
    R.get_or_init(|| {
        Re::new(&format!(
            r"^(~~)(?=[^{WS}~])((?:\\[^\n\r\x{{2028}}\x{{2029}}]|[^\\])*?(?:\\[^\n\r\x{{2028}}\x{{2029}}]|[^{WS}~\\]))\1(?=[^~]|$)"
        ))
    })
}

fn first_group<'t>(c: &super::re::Captures<'t>) -> Option<&'t str> {
    (1..=6).find_map(|i| g(c, i).filter(|s| !s.is_empty()))
}

impl Lexer {
    fn unescape(&self, s: &str) -> String {
        replace_all(&rules().any_punctuation, s, |c| gs(c, 1).to_string())
    }

    fn output_link(&mut self, cap0: &str, cap1: &str, href: String, title: Option<String>, raw: &str) -> Token {
        let text = replace_all(OUTPUT_LINK_RE.get_or_init(|| Re::new(r"\\([\[\]])")), cap1, |c| gs(c, 1).to_string());
        self.in_link = true;
        let toks = self.inline_tokens_new(&text);
        self.in_link = false;
        let mut t = Token::new(if cap0.starts_with('!') { Ty::Image } else { Ty::Link }, raw);
        t.href = href;
        t.title = title.filter(|s| !s.is_empty());
        t.text = text;
        t.tokens = Some(tokvec(toks));
        t
    }

    pub(super) fn inline_tokens_new(&mut self, src: &str) -> Vec<Token> {
        let mut v = Vec::new();
        self.inline_tokens(src, &mut v);
        v
    }

    fn t_escape(&mut self, src: &str) -> Option<Token> {
        let cap = rules().escape.exec(src)?;
        let mut t = Token::new(Ty::Escape, g0(&cap));
        t.text = gs(&cap, 1).to_string();
        Some(t)
    }

    fn t_tag(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let cap = r.tag.exec(src)?;
        let c0 = g0(&cap);
        if !self.in_link && r.start_a_tag.test(c0) {
            self.in_link = true;
        } else if self.in_link && r.end_a_tag.test(c0) {
            self.in_link = false;
        }
        if !self.in_raw_block && r.start_pre_script.test(c0) {
            self.in_raw_block = true;
        } else if self.in_raw_block && r.end_pre_script.test(c0) {
            self.in_raw_block = false;
        }
        let mut t = Token::new(Ty::Html, c0);
        t.text = c0.to_string();
        Some(t)
    }

    fn t_link(&mut self, src: &str) -> Option<Token> {
        let cap = rules().link.exec(src)?;
        let mut cap0 = g0(&cap).to_string();
        let cap1 = gs(&cap, 1).to_string();
        let mut cap2 = gs(&cap, 2).to_string();
        let mut cap3 = gs(&cap, 3).to_string();
        let trimmed_url = js_trim(&cap2).to_string();
        if trimmed_url.starts_with('<') {
            if !trimmed_url.ends_with('>') {
                return None;
            }
            let rtrim_slash = rtrim(&trimmed_url[..trimmed_url.len() - 1], '\\');
            if (trimmed_url.len() - rtrim_slash.len()).is_multiple_of(2) {
                return None;
            }
        } else {
            let last_paren = find_closing_bracket(&cap2, '(', ')');
            if last_paren == -2 {
                return None;
            }
            if last_paren > -1 {
                let start = if cap0.starts_with('!') { 5 } else { 4 };
                let link_len = start + cap1.len() + last_paren as usize;
                cap2.truncate(last_paren as usize);
                let cut = link_len.min(cap0.len());
                cap0 = js_trim(cap0.get(..cut).unwrap_or(&cap0)).to_string();
                cap3.clear();
            }
        }
        let mut href = cap2;
        let title = if cap3.is_empty() { String::new() } else { cap3[1..cap3.len() - 1].to_string() };
        href = js_trim(&href).to_string();
        if href.starts_with('<') {
            href = href[1..href.len().saturating_sub(1).max(1)].to_string();
        }
        let href = if href.is_empty() { href } else { self.unescape(&href) };
        let title = if title.is_empty() { title } else { self.unescape(&title) };
        let raw = cap0.clone();
        Some(self.output_link(&cap0, &cap1, href, Some(title), &raw))
    }

    fn t_reflink(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let cap = r.reflink.exec(src).or_else(|| r.nolink.exec(src))?;
        let key_src = g(&cap, 2).filter(|s| !s.is_empty()).unwrap_or(gs(&cap, 1));
        let link_string = r.multiple_space_replace(key_src);
        let Some((href, title)) = self.links.get(&link_string.to_lowercase()).cloned() else {
            let text = &g0(&cap)[..1];
            let mut t = Token::new(Ty::Text, text);
            t.text = text.to_string();
            return Some(t);
        };
        let (c0, c1) = (g0(&cap).to_string(), gs(&cap, 1).to_string());
        Some(self.output_link(&c0, &c1, href, title, &c0))
    }

    fn t_em_strong(&mut self, src: &str, masked: &str, prev_char: &str) -> Option<Token> {
        let r = rules();
        let cap = r.em_strong_l_delim.exec(src)?;
        if (1..=4).all(|i| g(&cap, i).is_none()) {
            return None;
        }
        // _ 는 두 영숫자 사이에 올 수 없다
        if g(&cap, 4).is_some() && !prev_char.is_empty() && r.unicode_alnum.test(prev_char) {
            return None;
        }
        let next_char = g(&cap, 1).or(g(&cap, 3)).unwrap_or("");
        if !(next_char.is_empty() || prev_char.is_empty() || r.punctuation.exec(prev_char).is_some()) {
            return None;
        }
        let l_length = g0(&cap).chars().count() as i64 - 1;
        let end_re = if g0(&cap).starts_with('*') { &r.em_strong_r_delim_ast } else { &r.em_strong_r_delim_und };
        let start = (masked.len() as i64 - src.len() as i64 + l_length).max(0) as usize;
        let masked = masked.get(start..)?;
        let mut delim_total = l_length;
        let mut mid_delim_total = 0i64;
        let mut pos = 0;
        while let Some(m) = end_re.exec_at(masked, pos) {
            let whole = m.get(0).unwrap();
            pos = if whole.end() > whole.start() { whole.end() } else { whole.end() + 1 };
            let Some(r_delim) = first_group(&m) else { continue };
            let mut r_length = r_delim.chars().count() as i64;
            if g(&m, 3).is_some() || g(&m, 4).is_some() {
                delim_total += r_length;
                continue;
            } else if (g(&m, 5).is_some() || g(&m, 6).is_some()) && l_length % 3 != 0 && (l_length + r_length) % 3 == 0 {
                mid_delim_total += r_length;
                continue;
            }
            delim_total -= r_length;
            if delim_total > 0 {
                continue;
            }
            r_length = r_length.min(r_length + delim_total + mid_delim_total);
            let last_char_len = whole.as_str().chars().next().map_or(0, char::len_utf8);
            let end = (l_length as usize + whole.start() + last_char_len + r_length.max(0) as usize).min(src.len());
            let raw = &src[..end];
            let odd = l_length.min(r_length) % 2 != 0;
            let (text, ty) = if odd { (&raw[1..raw.len() - 1], Ty::Em) } else { (&raw[2..raw.len() - 2], Ty::Strong) };
            let mut t = Token::new(ty, raw);
            t.text = text.to_string();
            t.tokens = Some(tokvec(self.inline_tokens_new(text)));
            return Some(t);
        }
        None
    }

    fn t_codespan(&mut self, src: &str) -> Option<Token> {
        let cap = rules().codespan.exec(src)?;
        let mut text = gs(&cap, 2).replace('\n', " ");
        let has_non_space = text.chars().any(|c| c != ' ');
        if has_non_space && text.starts_with(' ') && text.ends_with(' ') && text.len() >= 2 {
            text = text[1..text.len() - 1].to_string();
        }
        let mut t = Token::new(Ty::Codespan, g0(&cap));
        t.text = text;
        Some(t)
    }

    fn t_br(&mut self, src: &str) -> Option<Token> {
        let cap = rules().br.exec(src)?;
        Some(Token::new(Ty::Br, g0(&cap)))
    }

    fn t_del(&mut self, src: &str, masked: &str, prev_char: &str) -> Option<Token> {
        let r = rules();
        if self.strict_del {
            let cap = strict_del_re().exec(src)?;
            let text = gs(&cap, 2);
            let mut t = Token::new(Ty::Del, g0(&cap));
            t.text = text.to_string();
            t.tokens = Some(tokvec(self.inline_tokens_new(text)));
            return Some(t);
        }
        let cap = r.del_l_delim.exec(src)?;
        let next_char = g(&cap, 1).unwrap_or("");
        if !(next_char.is_empty() || prev_char.is_empty() || r.punctuation.exec(prev_char).is_some()) {
            return None;
        }
        let l_length = g0(&cap).chars().count() as i64 - 1;
        let start = (masked.len() as i64 - src.len() as i64 + l_length).max(0) as usize;
        let masked = masked.get(start..)?;
        let mut delim_total = l_length;
        let mut pos = 0;
        while let Some(m) = r.del_r_delim.exec_at(masked, pos) {
            let whole = m.get(0).unwrap();
            pos = if whole.end() > whole.start() { whole.end() } else { whole.end() + 1 };
            let Some(r_delim) = first_group(&m) else { continue };
            let mut r_length = r_delim.chars().count() as i64;
            if r_length != l_length {
                continue;
            }
            if g(&m, 3).is_some() || g(&m, 4).is_some() {
                delim_total += r_length;
                continue;
            }
            delim_total -= r_length;
            if delim_total > 0 {
                continue;
            }
            r_length = r_length.min(r_length + delim_total);
            let last_char_len = whole.as_str().chars().next().map_or(0, char::len_utf8);
            let end = (l_length as usize + whole.start() + last_char_len + r_length.max(0) as usize).min(src.len());
            let raw = &src[..end];
            let ll = l_length as usize;
            let text = &raw[ll..raw.len() - ll];
            let mut t = Token::new(Ty::Del, raw);
            t.text = text.to_string();
            t.tokens = Some(tokvec(self.inline_tokens_new(text)));
            return Some(t);
        }
        None
    }

    fn t_autolink(&mut self, src: &str) -> Option<Token> {
        let cap = rules().autolink.exec(src)?;
        let text = gs(&cap, 1).to_string();
        let href = if g(&cap, 2) == Some("@") { format!("mailto:{text}") } else { text.clone() };
        Some(link_token(g0(&cap), text, href))
    }

    fn t_url(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let cap = r.url.exec(src)?;
        let (text, href, raw);
        if g(&cap, 2) == Some("@") {
            text = g0(&cap).to_string();
            href = format!("mailto:{text}");
            raw = text.clone();
        } else {
            let mut c0 = g0(&cap).to_string();
            loop {
                let prev = c0.clone();
                c0 = r.backpedal.exec(&c0).map(|c| g0(&c).to_string()).unwrap_or_default();
                if prev == c0 {
                    break;
                }
            }
            text = c0.clone();
            href = if g(&cap, 1) == Some("www.") { format!("http://{c0}") } else { c0.clone() };
            raw = c0;
        }
        Some(link_token(&raw, text, href))
    }

    fn t_inline_text(&mut self, src: &str) -> Option<Token> {
        let cap = rules().inline_text.exec(src)?;
        let mut t = Token::new(Ty::Text, g0(&cap));
        t.text = g0(&cap).to_string();
        Some(t)
    }
}

static OUTPUT_LINK_RE: OnceLock<Re> = OnceLock::new();

fn link_token(raw: &str, text: String, href: String) -> Token {
    let mut t = Token::new(Ty::Link, raw);
    let mut inner = Token::new(Ty::Text, text.clone());
    inner.text = text.clone();
    t.text = text;
    t.href = href;
    t.tokens = Some(tokvec(vec![inner]));
    t
}

/// 앞 글자(`token.raw.slice(-1)`). JS는 UTF-16 단위라 astral 문자는 구두점·영숫자가 아닌 낱개 서로게이트가 된다.
fn last_unit(s: &str) -> String {
    match s.chars().last() {
        Some(c) if c.len_utf16() == 2 => "\u{e000}".to_string(),
        Some(c) => c.to_string(),
        None => String::new(),
    }
}

impl Lexer {
    pub(super) fn inline_tokens(&mut self, src: &str, tokens: &mut Vec<Token>) {
        let r = rules();
        let mut masked = src.to_string();

        // 참조 링크 가리기
        if !self.links.is_empty() {
            let mut pos = 0;
            while let Some(m) = r.reflink_search.exec_at(&masked, pos) {
                let w = m.get(0).unwrap();
                let (s, e) = (w.start(), w.end());
                let inner_ok = {
                    let t = w.as_str();
                    let from = t.rfind('[').map_or(0, |i| i + 1);
                    let key = &t[from..t.len() - 1];
                    self.links.contains_key(key)
                };
                if inner_ok {
                    masked.replace_range(s..e, &format!("[{}]", "a".repeat(e - s - 2)));
                }
                pos = e.max(s + 1);
            }
        }
        // 이스케이프된 문자 가리기(바이트 길이 보존)
        let mut pos = 0;
        while let Some(m) = r.any_punctuation.exec_at(&masked, pos) {
            let w = m.get(0).unwrap();
            let (s, e) = (w.start(), w.end());
            masked.replace_range(s..e, &"+".repeat(e - s));
            pos = e;
        }
        // 다른 블록 가리기
        let mut pos = 0;
        while let Some(m) = r.block_skip.exec_at(&masked, pos) {
            let w = m.get(0).unwrap();
            let (s, e) = (w.start(), w.end());
            masked.replace_range(s..e, &format!("[{}]", "a".repeat(e - s - 2)));
            pos = e;
        }

        let mut keep_prev_char = false;
        let mut prev_char = String::new();
        let mut src = src;
        let mut src_length = usize::MAX;
        while !src.is_empty() {
            if src.len() < src_length {
                src_length = src.len();
            } else {
                break;
            }
            if !keep_prev_char {
                prev_char.clear();
            }
            keep_prev_char = false;

            if let Some(t) = self.t_escape(src) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_tag(src) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_link(src) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_reflink(src) {
                src = &src[t.raw.len()..];
                if t.ty == Ty::Text && tokens.last().is_some_and(|l| l.ty == Ty::Text) {
                    let last = tokens.last_mut().unwrap();
                    last.raw.push_str(&t.raw);
                    last.text.push_str(&t.text);
                } else {
                    tokens.push(t);
                }
                continue;
            }
            if let Some(t) = self.t_em_strong(src, &masked, &prev_char) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_codespan(src) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_br(src) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_del(src, &masked, &prev_char) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_autolink(src) {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if !self.in_link
                && let Some(t) = self.t_url(src)
            {
                src = &src[t.raw.len()..];
                tokens.push(t);
                continue;
            }
            if let Some(t) = self.t_inline_text(src) {
                src = &src[t.raw.len()..];
                if !t.raw.ends_with('_') {
                    prev_char = last_unit(&t.raw);
                }
                keep_prev_char = true;
                if let Some(last) = tokens.last_mut().filter(|l| l.ty == Ty::Text) {
                    last.raw.push_str(&t.raw);
                    last.text.push_str(&t.text);
                } else {
                    tokens.push(t);
                }
                continue;
            }
            break;
        }
    }
}

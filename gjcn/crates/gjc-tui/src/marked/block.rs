//! 블록 렉서(원본 `Lexer.blockTokens`)와 블록 토크나이저(`Tokenizer`의 block 쪽).

use super::helpers::*;
use super::re::{Re, g, g0, gs};
use super::rules::rules;
use super::{Links, TableCell, Token, TokVec, Ty, tokvec};
use std::sync::OnceLock;

pub(super) struct QItem {
    pub src: String,
    pub tokens: TokVec,
}

pub struct Lexer {
    pub(super) links: Links,
    pub(super) queue: Vec<QItem>,
    pub(super) in_link: bool,
    pub(super) in_raw_block: bool,
    pub(super) top: bool,
    pub(super) strict_del: bool,
}

/// 목록 항목 정규식(글머리표 종류별), 그리고 들여쓰기 0..3별 보조 정규식.
struct ListRes {
    item: [Re; 5],
    next_bullet: [Re; 4],
    hr: [Re; 4],
    fences: [Re; 4],
    heading: [Re; 4],
    html: [Re; 4],
    blockquote: [Re; 4],
}

fn list_res() -> &'static ListRes {
    static R: OnceLock<ListRes> = OnceLock::new();
    R.get_or_init(|| {
        let item = |bull: &str| Re::new(&format!(r"^( {{0,3}}{bull})((?:[\t ][^\n]*)?(?:\n|$))"));
        let each = |f: &dyn Fn(usize) -> String| [0, 1, 2, 3].map(|i| Re::new(&f(i)));
        ListRes {
            item: [
                item(r"\*"),
                item(r"\-"),
                item(r"\+"),
                item(r"[0-9]{1,9}\."),
                item(r"[0-9]{1,9}\)"),
            ],
            next_bullet: each(&|i| format!(r"^ {{0,{i}}}(?:[*+-]|[0-9]{{1,9}}[.)])((?:[ \t][^\n]*)?(?:\n|$))")),
            hr: each(&|i| format!(r"^ {{0,{i}}}((?:- *){{3,}}|(?:_ *){{3,}}|(?:\* *){{3,}})(?:\n+|$)")),
            fences: each(&|i| format!(r"^ {{0,{i}}}(?:```|~~~)")),
            heading: each(&|i| format!(r"^ {{0,{i}}}#")),
            html: each(&|i| format!(r"(?i)^ {{0,{i}}}<(?:[a-z][^\n\r\x{{2028}}\x{{2029}}]*>|!--)")),
            blockquote: each(&|i| format!(r"^ {{0,{i}}}>")),
        }
    })
}

fn non_space_index(s: &str) -> Option<usize> {
    s.find(|c| c != ' ')
}

/// 전역 치환(`str.replace(/re/g, ...)`).
pub(super) fn replace_all(re: &Re, s: &str, mut f: impl FnMut(&super::re::Captures) -> String) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    let mut last = 0;
    while pos <= s.len() {
        let Some(c) = re.exec_at(s, pos) else { break };
        let m = c.get(0).unwrap();
        out.push_str(&s[last..m.start()]);
        out.push_str(&f(&c));
        last = m.end();
        pos = if m.end() == m.start() { m.end() + s[m.end()..].chars().next().map_or(1, |c| c.len_utf8()) } else { m.end() };
    }
    out.push_str(&s[last.min(s.len())..]);
    out
}

fn indent_code_compensation(raw: &str, text: &str) -> String {
    let lead: String = raw.chars().take_while(|c| is_js_ws(*c)).collect();
    if lead.is_empty() || !raw[lead.len()..].starts_with("```") {
        return text.to_string();
    }
    let indent_units = lead.encode_utf16().count();
    text.split('\n')
        .map(|node| {
            let ind: usize = node.chars().take_while(|c| is_js_ws(*c)).map(|c| c.len_utf16()).sum();
            if ind == 0 {
                node.to_string()
            } else if ind >= indent_units {
                slice_units(node, indent_units).to_string()
            } else {
                node.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Lexer {
    pub fn new(strict_del: bool) -> Self {
        Self { links: Links::new(), queue: Vec::new(), in_link: false, in_raw_block: false, top: true, strict_del }
    }

    pub fn lex(&mut self, src: &str) -> Vec<Token> {
        let src = src.replace("\r\n", "\n").replace('\r', "\n");
        let mut tokens = Vec::new();
        self.block_tokens(&src, &mut tokens, false);
        let mut i = 0;
        while i < self.queue.len() {
            let (qsrc, qtokens) = (self.queue[i].src.clone(), self.queue[i].tokens.clone());
            let mut taken = std::mem::take(&mut *qtokens.borrow_mut());
            self.inline_tokens(&qsrc, &mut taken);
            *qtokens.borrow_mut() = taken;
            i += 1;
        }
        self.queue.clear();
        tokens
    }

    pub(super) fn inline(&mut self, src: &str) -> TokVec {
        let tv = tokvec(Vec::new());
        self.queue.push(QItem { src: src.to_string(), tokens: tv.clone() });
        tv
    }

    fn set_last_queue_src(&mut self, src: &str) {
        if let Some(q) = self.queue.last_mut() {
            q.src = src.to_string();
        }
    }

    pub(super) fn block_tokens(&mut self, src: &str, tokens: &mut Vec<Token>, mut last_paragraph_clipped: bool) {
        let mut src = src;
        let mut src_length = usize::MAX;
        while !src.is_empty() {
            if src.len() < src_length {
                src_length = src.len();
            } else {
                break; // 원본은 무한 루프 오류를 던진다
            }

            // newline
            if let Some(tok) = self.t_space(src) {
                src = &src[tok.raw.len()..];
                if tok.raw.len() == 1 && !tokens.is_empty() {
                    tokens.last_mut().unwrap().raw.push('\n');
                } else {
                    tokens.push(tok);
                }
                continue;
            }
            // code
            if let Some(tok) = self.t_code(src) {
                src = &src[tok.raw.len()..];
                if let Some(last) = tokens.last_mut().filter(|t| matches!(t.ty, Ty::Paragraph | Ty::Text)) {
                    if !last.raw.ends_with('\n') {
                        last.raw.push('\n');
                    }
                    last.raw.push_str(&tok.raw);
                    last.text.push('\n');
                    last.text.push_str(&tok.text);
                    let t = last.text.clone();
                    self.set_last_queue_src(&t);
                } else {
                    tokens.push(tok);
                }
                continue;
            }
            // fences
            if let Some(tok) = self.t_fences(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // heading
            if let Some(tok) = self.t_heading(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // hr
            if let Some(tok) = self.t_hr(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // blockquote
            if let Some(tok) = self.t_blockquote(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // list
            if let Some(tok) = self.t_list(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // html
            if let Some(tok) = self.t_html(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // def
            if let Some(tok) = self.t_def(src) {
                src = &src[tok.raw.len()..];
                if let Some(last) = tokens.last_mut().filter(|t| matches!(t.ty, Ty::Paragraph | Ty::Text)) {
                    if !last.raw.ends_with('\n') {
                        last.raw.push('\n');
                    }
                    last.raw.push_str(&tok.raw);
                    last.text.push('\n');
                    last.text.push_str(&tok.raw);
                    let t = last.text.clone();
                    self.set_last_queue_src(&t);
                } else if !self.links.contains_key(&tok.tag) {
                    self.links.insert(tok.tag.clone(), (tok.href.clone(), tok.title.clone()));
                    tokens.push(tok);
                }
                continue;
            }
            // table (gfm)
            if let Some(tok) = self.t_table(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // lheading
            if let Some(tok) = self.t_lheading(src) {
                src = &src[tok.raw.len()..];
                tokens.push(tok);
                continue;
            }
            // top-level paragraph
            if self.top
                && let Some(tok) = self.t_paragraph(src)
            {
                if last_paragraph_clipped && tokens.last().is_some_and(|t| t.ty == Ty::Paragraph) {
                    let last = tokens.last_mut().unwrap();
                    if !last.raw.ends_with('\n') {
                        last.raw.push('\n');
                    }
                    last.raw.push_str(&tok.raw);
                    last.text.push('\n');
                    last.text.push_str(&tok.text);
                    self.queue.pop();
                    let t = last.text.clone();
                    self.set_last_queue_src(&t);
                } else {
                    tokens.push(tok.clone());
                }
                last_paragraph_clipped = false;
                src = &src[tok.raw.len()..];
                continue;
            }
            // text
            if let Some(tok) = self.t_text(src) {
                src = &src[tok.raw.len()..];
                if let Some(last) = tokens.last_mut().filter(|t| t.ty == Ty::Text) {
                    if !last.raw.ends_with('\n') {
                        last.raw.push('\n');
                    }
                    last.raw.push_str(&tok.raw);
                    last.text.push('\n');
                    last.text.push_str(&tok.text);
                    self.queue.pop();
                    let t = last.text.clone();
                    self.set_last_queue_src(&t);
                } else {
                    tokens.push(tok);
                }
                continue;
            }
            break; // 원본은 무한 루프 오류를 던진다
        }
        self.top = true;
    }

    fn t_space(&mut self, src: &str) -> Option<Token> {
        let cap = rules().newline.exec(src)?;
        if g0(&cap).is_empty() {
            return None;
        }
        Some(Token::new(Ty::Space, g0(&cap)))
    }

    fn t_code(&mut self, src: &str) -> Option<Token> {
        let cap = rules().code.exec(src)?;
        let raw = trim_trailing_blank_lines(g0(&cap));
        // codeRemoveIndent: 줄마다 `^(?: {1,4}| {0,3}\t)` 제거
        let text = raw
            .split('\n')
            .map(|l| {
                let sp = l.bytes().take_while(|b| *b == b' ').count();
                if sp >= 1 {
                    &l[sp.min(4)..]
                } else if let Some(rest) = l.strip_prefix('\t') {
                    rest
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut t = Token::new(Ty::Code, raw);
        t.text = text;
        Some(t)
    }

    fn t_fences(&mut self, src: &str) -> Option<Token> {
        let cap = rules().fences.exec(src)?;
        let raw = g0(&cap).to_string();
        let text = indent_code_compensation(&raw, gs(&cap, 3));
        let lang2 = gs(&cap, 2);
        let lang = if lang2.is_empty() {
            String::new()
        } else {
            replace_all(&rules().any_punctuation, js_trim(lang2), |c| gs(c, 1).to_string())
        };
        let mut t = Token::new(Ty::Code, raw);
        t.text = text;
        t.lang = Some(lang);
        Some(t)
    }

    fn t_heading(&mut self, src: &str) -> Option<Token> {
        let cap = rules().heading.exec(src)?;
        let mut text = js_trim(gs(&cap, 2)).to_string();
        if text.ends_with('#') {
            let trimmed = rtrim(&text, '#').to_string();
            if trimmed.is_empty() || trimmed.ends_with(' ') {
                text = js_trim(&trimmed).to_string();
            }
        }
        let mut t = Token::new(Ty::Heading, rtrim(g0(&cap), '\n'));
        t.depth = gs(&cap, 1).len();
        t.tokens = Some(self.inline(&text));
        t.text = text;
        Some(t)
    }

    fn t_hr(&mut self, src: &str) -> Option<Token> {
        let cap = rules().hr.exec(src)?;
        Some(Token::new(Ty::Hr, rtrim(g0(&cap), '\n')))
    }

    pub(super) fn t_blockquote(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let cap = r.blockquote.exec(src)?;
        let mut lines: Vec<String> = rtrim(g0(&cap), '\n').split('\n').map(str::to_string).collect();
        let mut raw = String::new();
        let mut text = String::new();
        let mut tokens: Vec<Token> = Vec::new();

        while !lines.is_empty() {
            let mut in_bq = false;
            let mut current: Vec<String> = Vec::new();
            let mut i = 0;
            while i < lines.len() {
                if r.block_quote_start.test(&lines[i]) {
                    current.push(lines[i].clone());
                    in_bq = true;
                } else if !in_bq {
                    current.push(lines[i].clone());
                } else {
                    break;
                }
                i += 1;
            }
            lines = lines.split_off(i);

            let current_raw = current.join("\n");
            // 세트텍스트 연속줄 앞에 공백 4칸을 붙여 세트텍스트로 읽히지 않게 한다
            let replaced = replace_all(&r.blockquote_setext, &current_raw, |c| format!("\n    {}", gs(c, 1)));
            let current_text = replaced
                .split('\n')
                .map(|l| match r.blockquote_setext2.exec(l) {
                    Some(c) => &l[g0(&c).len()..],
                    None => l,
                })
                .collect::<Vec<_>>()
                .join("\n");
            raw = if raw.is_empty() { current_raw } else { format!("{raw}\n{current_raw}") };
            text = if text.is_empty() { current_text.clone() } else { format!("{text}\n{current_text}") };

            let top = self.top;
            self.top = true;
            self.block_tokens(&current_text, &mut tokens, true);
            self.top = top;

            if lines.is_empty() {
                break;
            }

            match tokens.last().map(|t| t.ty) {
                Some(Ty::Code) => break,
                Some(Ty::Blockquote) => {
                    let old = tokens.last().unwrap().clone();
                    let new_text = format!("{}\n{}", old.raw, lines.join("\n"));
                    let Some(new_token) = self.t_blockquote(&new_text) else { break };
                    raw = format!("{}{}", &raw[..raw.len() - old.raw.len()], new_token.raw);
                    text = format!("{}{}", &text[..text.len() - old.text.len()], new_token.text);
                    *tokens.last_mut().unwrap() = new_token;
                    break;
                }
                Some(Ty::List) => {
                    let old = tokens.last().unwrap().clone();
                    let new_text = format!("{}\n{}", old.raw, lines.join("\n"));
                    let Some(new_token) = self.t_list(&new_text) else { break };
                    raw = format!("{}{}", &raw[..raw.len() - old.raw.len()], new_token.raw);
                    text = format!("{}{}", &text[..text.len() - old.raw.len()], new_token.raw);
                    let consumed = new_token.raw.len();
                    *tokens.last_mut().unwrap() = new_token;
                    lines = new_text[consumed.min(new_text.len())..].split('\n').map(str::to_string).collect();
                    continue;
                }
                _ => {}
            }
        }

        let mut t = Token::new(Ty::Blockquote, raw);
        t.children = tokens;
        t.text = text;
        Some(t)
    }

    pub(super) fn t_list(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let lr = list_res();
        let mut cap = r.list.exec(src)?;
        let bull0 = js_trim(gs(&cap, 1)).to_string();
        let ordered = bull0.chars().count() > 1;
        let mut list = Token::new(Ty::List, "");
        list.ordered = ordered;
        list.start = if ordered { bull0[..bull0.len() - 1].parse::<i64>().ok() } else { None };
        let last_ch = bull0.chars().last().unwrap_or('-');
        let item_re = &lr.item[match (ordered, last_ch) {
            (false, '*') => 0,
            (false, '-') => 1,
            (false, '+') => 2,
            (true, '.') => 3,
            _ => 4,
        }];

        let mut src = src;
        let mut ends_with_blank_line = false;
        while !src.is_empty() {
            let mut end_early = false;
            let mut item_contents = String::new();
            let Some(c) = item_re.exec(src) else { break };
            cap = c;
            if r.hr.test(src) {
                break;
            }
            let mut raw = g0(&cap).to_string();
            let cap1_len = gs(&cap, 1).chars().count();
            let cap2 = gs(&cap, 2).to_string();
            src = &src[raw.len()..];

            let mut line = expand_tabs(cap2.split('\n').next().unwrap_or(""), cap1_len);
            let mut next_line = src.split('\n').next().unwrap_or("").to_string();
            let mut blank_line = js_trim(&line).is_empty();

            let indent: usize;
            if blank_line {
                indent = cap1_len + 1;
            } else {
                let mut ind = non_space_index(&line).unwrap_or(0);
                if ind > 4 {
                    ind = 1;
                }
                item_contents = line[ind..].to_string();
                indent = ind + cap1_len;
            }

            if blank_line && is_blank_line(&next_line) {
                raw.push_str(&next_line);
                raw.push('\n');
                src = if next_line.len() + 1 >= src.len() { "" } else { &src[next_line.len() + 1..] };
                end_early = true;
            }

            if !end_early {
                let ci = indent.saturating_sub(1).min(3);
                let (next_bullet, hr_re, fences_re, heading_re, html_re, bq_re) =
                    (&lr.next_bullet[ci], &lr.hr[ci], &lr.fences[ci], &lr.heading[ci], &lr.html[ci], &lr.blockquote[ci]);

                while !src.is_empty() {
                    let raw_line = src.split('\n').next().unwrap_or("").to_string();
                    next_line = raw_line.clone();
                    let next_line_without_tabs = next_line.replace('\t', "    ");

                    if fences_re.test(&next_line)
                        || heading_re.test(&next_line)
                        || html_re.test(&next_line)
                        || bq_re.test(&next_line)
                        || next_bullet.test(&next_line)
                        || hr_re.test(&next_line)
                    {
                        break;
                    }

                    if non_space_index(&next_line_without_tabs).is_some_and(|i| i >= indent) || js_trim(&next_line).is_empty() {
                        item_contents.push('\n');
                        item_contents.push_str(slice_units(&next_line_without_tabs, indent));
                    } else {
                        if blank_line {
                            break;
                        }
                        if non_space_index(&line.replace('\t', "    ")).is_some_and(|i| i >= 4) {
                            break;
                        }
                        if fences_re.test(&line) || heading_re.test(&line) || hr_re.test(&line) {
                            break;
                        }
                        item_contents.push('\n');
                        item_contents.push_str(&next_line);
                    }

                    blank_line = js_trim(&next_line).is_empty();
                    raw.push_str(&raw_line);
                    raw.push('\n');
                    src = if raw_line.len() + 1 >= src.len() { "" } else { &src[raw_line.len() + 1..] };
                    line = slice_units(&next_line_without_tabs, indent).to_string();
                }
            }

            if !list.loose {
                if ends_with_blank_line {
                    list.loose = true;
                } else if double_blank_line(&raw) {
                    ends_with_blank_line = true;
                }
            }

            let mut item = Token::new(Ty::ListItem, raw.clone());
            item.task = r.list_is_task.test(&item_contents);
            item.text = item_contents;
            list.items.push(item);
            list.raw.push_str(&raw);
        }

        let last = list.items.last_mut()?;
        last.raw = js_trim_end(&last.raw).to_string();
        last.text = js_trim_end(&last.text).to_string();
        list.raw = js_trim_end(&list.raw).to_string();

        // 항목 자식 토큰은 마지막 항목을 다듬은 뒤에 만든다
        for idx in 0..list.items.len() {
            self.top = false;
            let item_text = list.items[idx].text.clone();
            let mut children = Vec::new();
            self.block_tokens(&item_text, &mut children, false);
            list.items[idx].children = children;
            self.finish_task_item(&mut list, idx);

            if !list.loose {
                let item = &list.items[idx];
                let has_multiple = item.children.iter().any(|t| t.ty == Ty::Space && r.any_line.test(&t.raw));
                list.loose = has_multiple;
            }
        }

        if list.loose {
            for item in list.items.iter_mut() {
                item.loose = true;
                for t in item.children.iter_mut() {
                    if t.ty == Ty::Text {
                        t.ty = Ty::Paragraph;
                    }
                }
            }
        }
        Some(list)
    }

    /// 작업 목록 항목의 체크박스 처리(원본 `list()`의 항목 후처리).
    fn finish_task_item(&mut self, list: &mut Token, idx: usize) {
        let r = rules();
        let loose = list.loose;
        let item = &mut list.items[idx];
        let first_ty = item.children.first().map(|t| t.ty);
        if item.task && matches!(first_ty, Some(Ty::Text | Ty::Paragraph)) {
            item.text = remove_task(&item.text);
            let itok = &mut item.children[0];
            itok.raw = remove_task(&itok.raw);
            itok.text = remove_task(&itok.text);
            for q in self.queue.iter_mut().rev() {
                if r.list_is_task.test(&q.src) {
                    q.src = remove_task(&q.src);
                    break;
                }
            }
            if let Some(c) = r.list_task_checkbox.exec(&item.raw) {
                let boxed = g0(&c).to_string();
                let mut cb = Token::new(Ty::Checkbox, format!("{boxed} "));
                cb.checked = Some(boxed != "[ ]");
                item.checked = cb.checked;
                if loose {
                    let has_inline = item.children[0].tokens.is_some() && matches!(item.children[0].ty, Ty::Paragraph | Ty::Text);
                    if has_inline {
                        let t0 = &mut item.children[0];
                        t0.raw = format!("{}{}", cb.raw, t0.raw);
                        t0.text = format!("{}{}", cb.raw, t0.text);
                        t0.tokens.as_ref().unwrap().borrow_mut().insert(0, cb);
                    } else {
                        let mut p = Token::new(Ty::Paragraph, cb.raw.clone());
                        p.text = cb.raw.clone();
                        p.tokens = Some(tokvec(vec![cb]));
                        item.children.insert(0, p);
                    }
                } else {
                    item.children.insert(0, cb);
                }
            }
        } else if item.task {
            item.task = false;
        }
    }

    fn t_html(&mut self, src: &str) -> Option<Token> {
        let cap = rules().html.exec(src)?;
        let raw = trim_trailing_blank_lines(g0(&cap));
        let mut t = Token::new(Ty::Html, raw.clone());
        t.block = true;
        t.pre = matches!(g(&cap, 1), Some("pre" | "script" | "style"));
        t.text = raw;
        Some(t)
    }

    fn t_def(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let cap = r.def.exec(src)?;
        let tag = r.multiple_space_replace(&gs(&cap, 1).to_lowercase());
        let unescape = |s: &str| replace_all(&r.any_punctuation, s, |c| gs(c, 1).to_string());
        let href = match g(&cap, 2) {
            Some(h) if !h.is_empty() => {
                let stripped = match r.href_brackets.exec(h) {
                    Some(c) => gs(&c, 1).to_string(),
                    None => h.to_string(),
                };
                unescape(&stripped)
            }
            _ => String::new(),
        };
        let title = g(&cap, 3).filter(|t| !t.is_empty()).map(|t| unescape(&t[1..t.len() - 1]));
        let mut t = Token::new(Ty::Def, rtrim(g0(&cap), '\n'));
        t.tag = tag;
        t.href = href;
        t.title = title;
        Some(t)
    }

    fn t_table(&mut self, src: &str) -> Option<Token> {
        let r = rules();
        let cap = r.table.exec(src)?;
        let cap2 = gs(&cap, 2);
        if !cap2.contains([':', '|']) {
            return None; // 구분 줄에 | 나 : 가 없으면 세트텍스트 제목이다
        }
        let headers = split_cells(gs(&cap, 1), None);
        let aligns_src = cap2.strip_prefix('|').unwrap_or(cap2);
        let aligns_src = match r.table_trailing_pipe(aligns_src) {
            Some(n) => &aligns_src[..n],
            None => aligns_src,
        };
        let aligns_count = aligns_src.split('|').count();
        let cap3 = gs(&cap, 3);
        let rows: Vec<String> = if !js_trim(cap3).is_empty() {
            let cut = r.table_row_blank_line(cap3);
            cap3[..cut].split('\n').map(str::to_string).collect()
        } else {
            Vec::new()
        };
        if headers.len() != aligns_count {
            return None;
        }
        let mut item = Token::new(Ty::Table, rtrim(g0(&cap), '\n'));
        for h in &headers {
            let tokens = self.inline(h);
            item.header.push(TableCell { text: h.clone(), tokens });
        }
        for row in &rows {
            let cells = split_cells(row, Some(item.header.len()));
            let mut out = Vec::new();
            for cell in cells {
                let tokens = self.inline(&cell);
                out.push(TableCell { text: cell, tokens });
            }
            item.rows.push(out);
        }
        Some(item)
    }

    fn t_lheading(&mut self, src: &str) -> Option<Token> {
        if !has_setext_underline_before_paragraph_stop(src) {
            return None;
        }
        let cap = rules().lheading.exec(src)?;
        let text = js_trim(gs(&cap, 1)).to_string();
        let mut t = Token::new(Ty::Heading, rtrim(g0(&cap), '\n'));
        t.depth = if gs(&cap, 2).starts_with('=') { 1 } else { 2 };
        t.tokens = Some(self.inline(&text));
        t.text = text;
        Some(t)
    }

    fn t_paragraph(&mut self, src: &str) -> Option<Token> {
        let cap = rules().paragraph.exec(src)?;
        let c1 = gs(&cap, 1);
        let text = c1.strip_suffix('\n').unwrap_or(c1).to_string();
        let mut t = Token::new(Ty::Paragraph, g0(&cap));
        t.tokens = Some(self.inline(&text));
        t.text = text;
        Some(t)
    }

    fn t_text(&mut self, src: &str) -> Option<Token> {
        let cap = rules().text.exec(src)?;
        let mut t = Token::new(Ty::Text, g0(&cap));
        t.text = g0(&cap).to_string();
        t.tokens = Some(self.inline(g0(&cap)));
        Some(t)
    }
}

/// Skip the setext-heading rule for paragraphs with no underline line (`#7776`).
///
/// Mirrors `SETEXT_FIRST_STOP_REGEX` from upstream `packages/tui/src/components/markdown.ts`:
/// finds whichever comes first after a newline — a setext underline (`=+` or `-+`) or a
/// GFM `lheading` paragraph stop. Returns `true` only when the underline comes first.
pub(crate) fn has_setext_underline_before_paragraph_stop(src: &str) -> bool {
    if !src.contains('\n') {
        return false;
    }
    static SETEXT_FIRST_STOP: OnceLock<regex::Regex> = OnceLock::new();
    let re = SETEXT_FIRST_STOP.get_or_init(|| {
        regex::Regex::new(
            r"\n(?: {0,3}(?:=+|-+) *(?:\n|\z)|(\s*?\n| {4}| {0,3}(?:\t|#|>|`{3,}|~{3,}|(?:[*+-]|\d{1,9}[.)]) |<[^\n>]+>\n|\|?(?:[:\- ]*\|)+[:\- ]*\n)))",
        )
        .expect("SETEXT_FIRST_STOP regex")
    });
    match re.captures(src) {
        Some(caps) => caps.get(1).is_none(),
        None => false,
    }
}

fn is_blank_line(s: &str) -> bool {
    s.chars().all(|c| c == ' ' || c == '\t')
}

/// `/\n[ \t]*\n[ \t]*$/`
fn double_blank_line(raw: &str) -> bool {
    // 끝의 [ \t]* 를 떼고 \n, 그 앞의 [ \t]* 를 떼고 \n 이 있는지
    let a = raw.trim_end_matches([' ', '\t']);
    let Some(a) = a.strip_suffix('\n') else { return false };
    let b = a.trim_end_matches([' ', '\t']);
    b.ends_with('\n')
}

fn remove_task(s: &str) -> String {
    match rules().list_replace_task.exec(s) {
        Some(c) => s[g0(&c).len()..].to_string(),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod setext_guard_tests {
    use super::*;

    #[test]
    fn setext_guard_matches_unguarded_lheading_across_edge_cases() {
        let lines = [
            "Title",
            "two words",
            "",
            " ",
            "===",
            "---",
            "   --- ",
            "    ---",
            "--- x",
            "=",
            "- item",
            "- ",
            "-",
            "1. item",
            "* * *",
            "***",
            "> quote",
            "# atx",
            "#tag",
            "```",
            "~~~",
            "| a | b |",
            "|---|---|",
            "<div>",
            "<!-- note -->",
        ];
        // Verify guard never produces a false negative vs unguarded rules().lheading on any 1/2/3-line sample.
        for first in lines {
            if rules().lheading.exec(first).is_some() {
                assert!(has_setext_underline_before_paragraph_stop(first), "false negative on {first:?}");
            }
            for second in lines {
                let s2 = format!("{first}\n{second}");
                if rules().lheading.exec(&s2).is_some() {
                    assert!(has_setext_underline_before_paragraph_stop(&s2), "false negative on {s2:?}");
                }
                for third in lines {
                    let s3 = format!("{first}\n{second}\n{third}");
                    if rules().lheading.exec(&s3).is_some() {
                        assert!(has_setext_underline_before_paragraph_stop(&s3), "false negative on {s3:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn setext_guard_rejects_long_plain_paragraph_without_underline() {
        let paragraph = "word word word word word word word word word word word word\n".repeat(334);
        assert!(!has_setext_underline_before_paragraph_stop(&paragraph));
        let heading = format!("{paragraph}===\n\nbody");
        assert!(has_setext_underline_before_paragraph_stop(&heading));
    }
}
